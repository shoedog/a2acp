use bridge_core::accounting::{summarize_v1, UsageAttemptV1, UsageQueryV1, UsageSummaryV1};
// sqlite.rs — SQLite-backed SessionStore (spec §7, Task 9).

use bridge_core::{
    domain::{PeerTaskId, PendingKind, PendingRequest},
    error::BridgeError,
    harvest::{
        HarvestAuditBundleV1, HarvestAuditCommit, HarvestAuditStore, HarvestAuditStoreError,
        HarvestDecision, HarvestRawRecordV1, HarvestSanitizationDecisionV1,
    },
    ids::{AttemptId, NodeId, OperationId, SessionId, TaskId},
    ports::SessionStore,
    task_store::{durable_retention_ms, system_wall_now_ms, PersistenceClock},
};
use rusqlite::OptionalExtension;
use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

#[cfg(any(target_os = "linux", target_os = "macos", all(test, unix)))]
const HISTORY_PARENT_PROOF_PREFIX: &str = ".a2a-bridge-history-parent-proof-";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const HISTORY_PARENT_PROOF_ATTEMPTS: usize = 16;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const HISTORY_FILE_OPEN_ATTEMPTS: usize = 16;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryFileOpenState {
    Existing,
    ExclusiveCreate,
}

#[cfg(test)]
const HISTORY_TEST_HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
struct HistoryPrevalidationPauseHook {
    reached: std::sync::mpsc::Sender<()>,
    proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
static HISTORY_PREVALIDATION_PAUSE_HOOKS: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, HistoryPrevalidationPauseHook>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn history_prevalidation_pause(
    path: &std::path::Path,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let hook = HISTORY_PREVALIDATION_PAUSE_HOOKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(path);
    let Some(hook) = hook else {
        return Ok(());
    };
    hook.reached.send(()).map_err(|_| LedgerError::new(R::Io))?;
    hook.proceed
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .map_err(|_| LedgerError::new(R::Io))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryFileOpenPausePoint {
    AfterInitialExistingNotFound,
    BeforeExclusiveCreate,
    BeforeExistingReopen,
    BeforeFdValidation,
    AfterFdValidation,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
struct HistoryFileOpenPauseHook {
    point: HistoryFileOpenPausePoint,
    reached: std::sync::mpsc::Sender<()>,
    proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryFileOpenObservedOutcome {
    Opened,
    Errno(i32),
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HistoryFileOpenObservation {
    state: HistoryFileOpenState,
    ordinal: usize,
    actual_syscall: bool,
    outcome: HistoryFileOpenObservedOutcome,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Default)]
struct HistoryFileOpenTestControl {
    injections: std::collections::VecDeque<(HistoryFileOpenState, i32)>,
    pauses: std::collections::VecDeque<HistoryFileOpenPauseHook>,
    observations: Vec<HistoryFileOpenObservation>,
    actual_syscalls: usize,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
static HISTORY_FILE_OPEN_TEST_CONTROLS: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, HistoryFileOpenTestControl>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn history_file_open_pause(
    path: &std::path::Path,
    point: HistoryFileOpenPausePoint,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let hook = {
        let mut controls = HISTORY_FILE_OPEN_TEST_CONTROLS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        controls.get_mut(path).and_then(|control| {
            let index = control
                .pauses
                .iter()
                .position(|pause| pause.point == point)?;
            control.pauses.remove(index)
        })
    };
    let Some(hook) = hook else {
        return Ok(());
    };
    hook.reached.send(()).map_err(|_| LedgerError::new(R::Io))?;
    hook.proceed
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .map_err(|_| LedgerError::new(R::Io))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn history_file_open_injected_errno(
    path: &std::path::Path,
    state: HistoryFileOpenState,
) -> Option<i32> {
    let mut controls = HISTORY_FILE_OPEN_TEST_CONTROLS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let control = controls.get_mut(path)?;
    let index = control
        .injections
        .iter()
        .position(|(candidate, _)| *candidate == state)?;
    control.injections.remove(index).map(|(_, errno)| errno)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn history_file_open_record(path: &std::path::Path, observation: HistoryFileOpenObservation) {
    let mut controls = HISTORY_FILE_OPEN_TEST_CONTROLS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(control) = controls.get_mut(path) {
        if observation.actual_syscall {
            control.actual_syscalls += 1;
        }
        control.observations.push(observation);
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryParentProofFailpoint {
    AfterValidatedCreate,
    BeforeUnlink,
    Random,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Default)]
struct HistoryParentProofTestHooks {
    failpoint: Option<HistoryParentProofFailpoint>,
    random_names: std::collections::VecDeque<[u8; 32]>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
std::thread_local! {
    static HISTORY_PARENT_PROOF_TEST_HOOKS: std::cell::RefCell<HistoryParentProofTestHooks> =
        std::cell::RefCell::new(HistoryParentProofTestHooks::default());
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn history_parent_proof_failpoint(kind: HistoryParentProofFailpoint) -> bool {
    HISTORY_PARENT_PROOF_TEST_HOOKS.with(|slot| {
        let mut hooks = slot.borrow_mut();
        let armed = hooks.failpoint == Some(kind);
        if armed {
            hooks.failpoint = None;
        }
        armed
    })
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlatformBootstrapFailpoint {
    HostileEexist,
    IdentityMismatch,
    UnexpectedIo,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlatformBootstrapPausePoint {
    BeforeMkdir(usize),
    AfterMkdir(usize),
    AfterBootstrap,
    BeforeHandoff,
    BeforeHandoffParentCheck(usize),
    BeforeHandoffChildLookup(usize),
    AfterHandoffChildOpen(usize),
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
struct PlatformBootstrapPauseHook {
    path: std::path::PathBuf,
    point: PlatformBootstrapPausePoint,
    reached: std::sync::mpsc::Sender<()>,
    proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
static PLATFORM_BOOTSTRAP_PAUSE_HOOK: std::sync::OnceLock<
    Mutex<Option<PlatformBootstrapPauseHook>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
static PLATFORM_BOOTSTRAP_MKDIR_OUTCOMES: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, (usize, usize)>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn platform_bootstrap_pause(path: &std::path::Path, point: PlatformBootstrapPausePoint) {
    let slot = PLATFORM_BOOTSTRAP_PAUSE_HOOK.get_or_init(|| Mutex::new(None));
    let hook = {
        let mut slot = slot.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|hook| hook.path == path && hook.point == point)
        {
            slot.take()
        } else {
            None
        }
    };
    if let Some(hook) = hook {
        hook.reached.send(()).unwrap();
        hook.proceed.recv().unwrap();
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn platform_bootstrap_record_mkdir(path: &std::path::Path, created: bool) {
    let mut outcomes = PLATFORM_BOOTSTRAP_MKDIR_OUTCOMES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    let outcome = outcomes.entry(path.to_path_buf()).or_default();
    if created {
        outcome.0 += 1;
    } else {
        outcome.1 += 1;
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
std::thread_local! {
    static PLATFORM_BOOTSTRAP_FAILPOINT: std::cell::Cell<Option<PlatformBootstrapFailpoint>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn platform_bootstrap_failpoint(kind: PlatformBootstrapFailpoint) -> bool {
    PLATFORM_BOOTSTRAP_FAILPOINT.with(|slot| {
        if slot.get() == Some(kind) {
            slot.set(None);
            true
        } else {
            false
        }
    })
}
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
static HISTORY_ATTEMPT_ZERO_LINK_PROOFS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
struct PlatformOpenRaceHook {
    path: std::path::PathBuf,
    reached: std::sync::mpsc::Sender<()>,
    proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
#[derive(Default)]
struct PlatformOpenTestHooks {
    after_initial_probe: Option<PlatformOpenRaceHook>,
    while_untagged_under_schema_lock: Option<PlatformOpenRaceHook>,
    after_migrating_before_ready: Option<PlatformOpenRaceHook>,
    would_block: Option<(std::path::PathBuf, std::sync::mpsc::Sender<()>)>,
    fail_before_migrating_commit: Option<std::path::PathBuf>,
    fail_after_physical_verification: Option<std::path::PathBuf>,
}

#[cfg(test)]
static PLATFORM_OPEN_TEST_HOOKS: std::sync::OnceLock<Mutex<PlatformOpenTestHooks>> =
    std::sync::OnceLock::new();

#[cfg(test)]
static CONFIGURED_MIGRATION_FAIL_BEFORE_COMMIT: std::sync::OnceLock<
    Mutex<Option<std::path::PathBuf>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn configured_migration_fail_before_commit(
    path: Option<&std::path::Path>,
    allocation_kind: Option<HistoryAllocationKind>,
    allocation_table_preexisting: bool,
) -> Result<(), SchemaMigrationError> {
    if allocation_kind != Some(HistoryAllocationKind::Configured) || allocation_table_preexisting {
        return Ok(());
    }
    let mut armed = CONFIGURED_MIGRATION_FAIL_BEFORE_COMMIT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    if armed.as_deref() != path {
        return Ok(());
    }
    armed.take();
    Err(SchemaMigrationError::Sqlite(
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
            Some("deterministic configured migration pre-commit failure".into()),
        ),
    ))
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryTransactionPausePoint {
    Reserve,
    SetPinned,
}

#[cfg(test)]
struct HistoryTransactionPauseHook {
    path: std::path::PathBuf,
    point: HistoryTransactionPausePoint,
    reached: std::sync::mpsc::Sender<()>,
    proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static HISTORY_TRANSACTION_PAUSE_HOOK: std::sync::OnceLock<
    Mutex<Option<HistoryTransactionPauseHook>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
struct HistoryAdmissionContentionHook {
    path: std::path::PathBuf,
    reached: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
static HISTORY_ADMISSION_CONTENTION_HOOK: std::sync::OnceLock<
    Mutex<Option<HistoryAdmissionContentionHook>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn history_admission_contention_observed(path: Option<&std::path::Path>) {
    let hook = {
        let mut slot = HISTORY_ADMISSION_CONTENTION_HOOK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap();
        if slot
            .as_ref()
            .is_some_and(|hook| Some(hook.path.as_path()) == path)
        {
            slot.take()
        } else {
            None
        }
    };
    if let Some(hook) = hook {
        hook.reached.send(()).unwrap();
    }
}

#[cfg(test)]
fn history_transaction_pause(path: Option<&std::path::Path>, point: HistoryTransactionPausePoint) {
    let hook = {
        let mut slot = HISTORY_TRANSACTION_PAUSE_HOOK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap();
        if slot
            .as_ref()
            .is_some_and(|hook| Some(hook.path.as_path()) == path && hook.point == point)
        {
            slot.take()
        } else {
            None
        }
    };
    if let Some(hook) = hook {
        hook.reached.send(()).unwrap();
        hook.proceed.recv().unwrap();
    }
}

#[cfg(test)]
fn platform_open_after_initial_probe(
    path: &std::path::Path,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let hook = {
        let mut hooks = PLATFORM_OPEN_TEST_HOOKS
            .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if hooks
            .after_initial_probe
            .as_ref()
            .is_some_and(|hook| hook.path == path)
        {
            hooks.after_initial_probe.take()
        } else {
            None
        }
    };
    let Some(hook) = hook else {
        return Ok(());
    };
    hook.reached.send(()).map_err(|_| LedgerError::new(R::Io))?;
    hook.proceed
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .map_err(|_| LedgerError::new(R::Io))
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum PlatformOpenPausePoint {
    WhileUntaggedUnderSchemaLock,
    AfterMigratingBeforeReady,
}

#[cfg(test)]
fn platform_open_pause(
    path: &std::path::Path,
    point: PlatformOpenPausePoint,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let hook = {
        let mut hooks = PLATFORM_OPEN_TEST_HOOKS
            .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = match point {
            PlatformOpenPausePoint::WhileUntaggedUnderSchemaLock => {
                &mut hooks.while_untagged_under_schema_lock
            }
            PlatformOpenPausePoint::AfterMigratingBeforeReady => {
                &mut hooks.after_migrating_before_ready
            }
        };
        if slot.as_ref().is_some_and(|hook| hook.path == path) {
            slot.take()
        } else {
            None
        }
    };
    let Some(hook) = hook else {
        return Ok(());
    };
    hook.reached.send(()).map_err(|_| LedgerError::new(R::Io))?;
    hook.proceed
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .map_err(|_| LedgerError::new(R::Io))
}

#[cfg(test)]
fn platform_open_would_block(path: &std::path::Path) {
    let hook = {
        let mut hooks = PLATFORM_OPEN_TEST_HOOKS
            .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if hooks
            .would_block
            .as_ref()
            .is_some_and(|(candidate, _)| candidate == path)
        {
            hooks.would_block.take()
        } else {
            None
        }
    };
    if let Some((_, observed)) = hook {
        let _ = observed.send(());
    }
}

#[cfg(test)]
fn platform_open_fail_before_migrating_commit(
    path: &std::path::Path,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    let mut hooks = PLATFORM_OPEN_TEST_HOOKS
        .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
        .lock()
        .unwrap();
    if hooks.fail_before_migrating_commit.as_deref() == Some(path) {
        hooks.fail_before_migrating_commit = None;
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Io,
        ));
    }
    Ok(())
}

#[cfg(test)]
fn platform_open_fail_after_physical_verification(
    path: &std::path::Path,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    let mut hooks = PLATFORM_OPEN_TEST_HOOKS
        .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
        .lock()
        .unwrap();
    if hooks.fail_after_physical_verification.as_deref() == Some(path) {
        hooks.fail_after_physical_verification = None;
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Io,
        ));
    }
    Ok(())
}

#[cfg(test)]
struct TaggedValidationSnapshotHook {
    reached: std::sync::mpsc::Sender<()>,
    proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
std::thread_local! {
    static TAGGED_VALIDATION_SNAPSHOT_HOOK: std::cell::RefCell<Option<TaggedValidationSnapshotHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn tagged_validation_after_metadata() {
    TAGGED_VALIDATION_SNAPSHOT_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook.reached.send(()).unwrap();
            hook.proceed.recv().unwrap();
        }
    });
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HistoryMutationFailpointKind {
    AdmissionCapacity,
    AdmissionIo,
    RetentionIo,
    TerminalSqliteFull,
    RecoveryIo,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq, Hash)]
struct HistoryMutationFailpoint {
    path: std::path::PathBuf,
    attempt_id: String,
    kind: HistoryMutationFailpointKind,
}

#[cfg(test)]
static HISTORY_MUTATION_FAILPOINTS: std::sync::OnceLock<Mutex<HashSet<HistoryMutationFailpoint>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
std::thread_local! {
    static CONFIGURED_V2_ADMISSION_PHASE: std::cell::RefCell<&'static str> =
        const { std::cell::RefCell::new("not_started") };
}

fn note_configured_v2_admission_phase(phase: &'static str) {
    #[cfg(test)]
    CONFIGURED_V2_ADMISSION_PHASE.with(|slot| *slot.borrow_mut() = phase);
    #[cfg(not(test))]
    let _ = phase;
}

#[cfg(test)]
fn configured_v2_admission_phase() -> &'static str {
    CONFIGURED_V2_ADMISSION_PHASE.with(|slot| *slot.borrow())
}

#[cfg(test)]
fn history_mutation_failpoint(
    path: Option<&std::path::Path>,
    attempt_id: &bridge_core::ids::AttemptId,
    kind: HistoryMutationFailpointKind,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    let Some(path) = path else {
        return Ok(());
    };
    let failpoint = HistoryMutationFailpoint {
        path: path.to_path_buf(),
        attempt_id: attempt_id.as_str().to_owned(),
        kind,
    };
    let mut armed = HISTORY_MUTATION_FAILPOINTS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !armed.remove(&failpoint) {
        return Ok(());
    }
    if failpoint.kind == HistoryMutationFailpointKind::AdmissionCapacity {
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected,
        ));
    }
    if failpoint.kind == HistoryMutationFailpointKind::TerminalSqliteFull {
        let error = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            Some("deterministic terminal SQLITE_FULL".into()),
        );
        return Err(history_error(&error));
    }
    Err(bridge_core::workflow_history::LedgerError::new(
        bridge_core::workflow_history::LedgerUnavailableReason::Io,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryAllocationKind {
    Configured,
    Platform,
}

/// Opaque proof that the owner-private platform history path was selected from
/// the process environment rather than supplied by a caller.
pub struct PlatformHistorySelection {
    path: std::path::PathBuf,
}

impl PlatformHistorySelection {
    /// The purely selected path. Inspecting it performs no filesystem access.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Open the selected owner-private history for concurrent offline/smoke use.
    pub fn open_concurrent(
        &self,
    ) -> Result<SqliteStore, bridge_core::workflow_history::LedgerError> {
        let bootstrap = bootstrap_selected_platform_history(&self.path)?;
        SqliteStore::open_selected_history(&self.path, bootstrap)
    }

    /// Open the selected owner-private task/history store for a process lifetime.
    pub fn open_lifetime(&self) -> Result<SqliteStore, bridge_core::workflow_history::LedgerError> {
        let bootstrap = bootstrap_selected_platform_history(&self.path)?;
        SqliteStore::open_selected_platform_history(&self.path, bootstrap)
    }
}

type HistoryAllocationRow = (String, String, i64, i64, i64, i64, i64, i64, i64, i64);
type AttemptIdentityAuthorityRow = (String, i64, Option<String>, String, i64, Option<String>);
type PersistedStructuredHistoryRowV1 = (
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
);
type PersistedStructuredHistoryRowV3 = (
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

impl HistoryAllocationKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Configured => "configured",
            Self::Platform => "platform",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "configured" => Some(Self::Configured),
            "platform" => Some(Self::Platform),
            _ => None,
        }
    }
}

fn configured_capacity_available(charged_bytes: u64, slots_used: u64) -> bool {
    use bridge_core::workflow_history::{
        CONFIGURED_SLOT_CHARGE, MAX_CHARGED_BYTES, MAX_TERMINAL_ROWS,
    };

    charged_bytes <= MAX_CHARGED_BYTES.saturating_sub(CONFIGURED_SLOT_CHARGE)
        && slots_used < MAX_TERMINAL_ROWS
}

#[derive(Debug)]
enum MigrationValidationError {
    MalformedLocator,
    ConflictingAuthority,
    AllocationKind,
    AllocationSchema,
    UnsupportedConfiguration,
    CapacityProtected,
    Corruption,
}

#[derive(Debug)]
enum SchemaMigrationError {
    Sqlite(rusqlite::Error),
    Validation(MigrationValidationError),
}

impl From<rusqlite::Error> for SchemaMigrationError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

struct HistoryParent {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    directory: std::fs::File,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    canonical_parent: std::path::PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    database_name: std::ffi::OsString,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    device: u64,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    inode: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
type PlatformSuffixObservation = (u64, u64, u32, u32, u32);

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)]
const PLATFORM_DIRECTORY_FILE_TYPE: u32 = libc::S_IFDIR as u32;

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct GuardedDirectory {
    file: std::fs::File,
    device: u64,
    inode: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct GuardedSuffix {
    name: std::ffi::OsString,
    c_name: std::ffi::CString,
    directory: GuardedDirectory,
    require_exact_0700: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PlatformHistoryBootstrap {
    canonical_anchor: std::path::PathBuf,
    expected_root: std::path::PathBuf,
    anchor: GuardedDirectory,
    suffix: Vec<GuardedSuffix>,
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct PlatformHistoryBootstrap;

struct HistoryDirectory {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    directory: std::fs::File,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    device: u64,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    inode: u64,
}

/// SQLite-backed [`SessionStore`] that persists `task_id ↔ session_id` mappings
/// and a per-task pending-request that is cleared atomically on first read.
pub struct SqliteStore {
    #[cfg(feature = "recovery-test-hooks")]
    pub pause_after_rejection: std::sync::OnceLock<Arc<tokio::sync::Notify>>,
    recovery: bridge_core::task_store::RecoveryFence,
    conn: Arc<Mutex<rusqlite::Connection>>,
    usage_conn: Mutex<Option<UsageConnectionV1>>,
    // Declared after `conn` so SQLite and its managed sidecars close before the
    // retained canonical-parent descriptor.
    history_parent: Option<HistoryParent>,
    now_ms: PersistenceClock,
    // Held for the store's lifetime: an exclusive advisory lock on `<path>.lock`
    // so only one `serve` owns a DB file (makes the boot sweep safe). `None` for
    // in-memory stores.
    _lock: Option<std::fs::File>,
    /// Canonical path for a file-backed workflow-history allocation. Configured mode
    /// uses it only for safe bridge lock derivation; platform mode also accounts sidecars.
    history_path: Option<std::path::PathBuf>,
    history_allocation_kind: Option<HistoryAllocationKind>,
    /// Per-attempt process leases are used only by the concurrent platform ledger.
    /// Configured primary stores retain their lifetime-exclusive database lock and
    /// in-memory stores need no cross-process ownership signal.
    history_attempt_lock_dir: Option<HistoryDirectory>,
    history_attempt_locks: Mutex<HashMap<String, std::fs::File>>,
    /// Sticky process-local refusal after a configured-history connection could
    /// not restore its exact pre-transaction `cache_spill` setting. Continuing
    /// to write would make the physical ticket proof depend on unknown primary-
    /// store connection policy.
    configured_history_quarantined: Arc<AtomicBool>,
}

struct ConfiguredHistoryWriteGuard<'a> {
    conn: &'a mut rusqlite::Connection,
    prior_cache_spill: Option<i64>,
    quarantine: Arc<AtomicBool>,
    wal_reset_proven: bool,
    restored: bool,
}

impl<'a> ConfiguredHistoryWriteGuard<'a> {
    fn begin(
        conn: &'a mut rusqlite::Connection,
        kind: Option<HistoryAllocationKind>,
        quarantine: Arc<AtomicBool>,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if kind != Some(HistoryAllocationKind::Configured) {
            return Ok(Self {
                conn,
                prior_cache_spill: None,
                quarantine,
                wal_reset_proven: false,
                restored: true,
            });
        }
        if quarantine.load(Ordering::Acquire) {
            return Err(LedgerError::new(R::Corruption));
        }

        let schema = validate_history_allocation_schema(conn)
            .map_err(|error| schema_migration_error(&error))?;
        let wal_reset_proven = if schema == HistoryAccountingSchema::V2
            && crate::history_accounting::journal_regime(conn)?
                == crate::history_accounting::JournalRegimeV2::Wal
        {
            let (busy, log, checkpointed): (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(|error| history_error(&error))?;
            busy == 0 && log == 0 && checkpointed == 0
        } else {
            false
        };

        let prior_cache_spill: i64 = conn
            .query_row("PRAGMA cache_spill", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        if let Err(error) = conn.pragma_update(None, "cache_spill", false) {
            if conn
                .pragma_update(None, "cache_spill", prior_cache_spill)
                .is_err()
            {
                quarantine.store(true, Ordering::Release);
            }
            return Err(history_error(&error));
        }
        let disabled = conn.query_row("PRAGMA cache_spill", [], |row| row.get::<_, i64>(0));
        match disabled {
            Ok(0) => {}
            Ok(_) => {
                if conn
                    .pragma_update(None, "cache_spill", prior_cache_spill)
                    .is_err()
                {
                    quarantine.store(true, Ordering::Release);
                }
                return Err(LedgerError::new(R::UnsupportedConfiguration));
            }
            Err(error) => {
                if conn
                    .pragma_update(None, "cache_spill", prior_cache_spill)
                    .is_err()
                {
                    quarantine.store(true, Ordering::Release);
                }
                return Err(history_error(&error));
            }
        }

        Ok(Self {
            conn,
            prior_cache_spill: Some(prior_cache_spill),
            quarantine,
            wal_reset_proven,
            restored: false,
        })
    }

    fn connection(&mut self) -> &mut rusqlite::Connection {
        self.conn
    }

    fn wal_reset_proven(&self) -> bool {
        self.wal_reset_proven
    }

    fn restore(&mut self) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let Some(prior) = self.prior_cache_spill else {
            self.restored = true;
            return Ok(());
        };
        let restored = self
            .conn
            .pragma_update(None, "cache_spill", prior)
            .and_then(|()| {
                self.conn
                    .query_row("PRAGMA cache_spill", [], |row| row.get::<_, i64>(0))
            });
        match restored {
            Ok(actual) if actual == prior => {
                self.restored = true;
                Ok(())
            }
            Ok(_) => {
                self.quarantine.store(true, Ordering::Release);
                Err(LedgerError::new(R::UnsupportedConfiguration))
            }
            Err(error) => {
                self.quarantine.store(true, Ordering::Release);
                Err(history_error(&error))
            }
        }
    }
}

impl Drop for ConfiguredHistoryWriteGuard<'_> {
    fn drop(&mut self) {
        if !self.restored && self.restore().is_err() {
            self.quarantine.store(true, Ordering::Release);
        }
    }
}

/// SQLite owns sidecar names within the same trusted directory as history allocations.
/// Retain only directory descriptors and database/sidecar identities. Opening or
/// closing these files outside SQLite can release another handle's POSIX locks;
/// SQLite itself coordinates same-inode connection teardown within the process.
struct UsageConnectionV1 {
    conn: rusqlite::Connection,
    allocation: Option<UsageAllocationV1>,
}
// The identity fields are read only by the Unix descriptor checks; other targets refuse history writers up front.
#[cfg_attr(not(unix), allow(dead_code))]
struct UsageAllocationV1 {
    parent: HistoryParent,
    path: std::path::PathBuf,
    files: Vec<(String, (u64, u64))>,
}
impl UsageAllocationV1 {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn check(&mut self, allow_missing_database: bool) -> Result<(), BridgeError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let mut check = || -> Result<(), LedgerError> {
            self.parent.revalidate()?;
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let name = history_child_name(&self.parent.database_name, suffix)?;
                let Some((dev, ino, links, _)) =
                    history_entry_identity_if_present(&self.parent.directory, &name, false)?
                else {
                    if self.files.iter().any(|(s, _)| s == suffix)
                        || (suffix.is_empty() && !allow_missing_database)
                    {
                        return Err(LedgerError::new(R::Open));
                    }
                    continue;
                };
                if links != 1 {
                    return Err(LedgerError::new(R::Open));
                }
                let identity = (dev, ino);
                if let Some((_, retained)) = self.files.iter().find(|(s, _)| s == suffix) {
                    if *retained != identity {
                        return Err(LedgerError::new(R::Open));
                    }
                } else {
                    self.files.push((suffix.to_owned(), identity));
                }
            }
            Ok(())
        };
        check().map_err(|_| BridgeError::StoreFailure)
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn restrict_permissions(&self) -> Result<(), BridgeError> {
        use std::os::fd::AsRawFd as _;
        let name = history_child_name(&self.parent.database_name, "")
            .map_err(|_| BridgeError::StoreFailure)?;
        // The canonical parent is the trusted namespace boundary. fchmodat with
        // flags=0 changes permissions without opening a database descriptor.
        if unsafe { libc::fchmodat(self.parent.directory.as_raw_fd(), name.as_ptr(), 0o600, 0) }
            != 0
        {
            return Err(BridgeError::StoreFailure);
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn restrict_permissions(&self) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn check(&mut self, _: bool) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
}
impl SqliteStore {
    fn with_usage_conn<T>(
        &self,
        f: impl FnOnce(&mut rusqlite::Connection) -> Result<T, BridgeError>,
    ) -> Result<T, BridgeError> {
        let mut slot = self
            .usage_conn
            .lock()
            .map_err(|_| BridgeError::StoreFailure)?;
        if slot.is_none() {
            let primary = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
            let read_only = primary
                .is_readonly(rusqlite::MAIN_DB)
                .map_err(|_| BridgeError::StoreFailure)?;
            let path = primary
                .path()
                .filter(|s| !s.is_empty())
                .map(|s| std::path::PathBuf::from(format!("{s}.usage-v1.sqlite")));
            drop(primary);
            let mut allocation = None;
            if let Some(path) = &path {
                let path = canonical_history_path(path).map_err(|_| BridgeError::StoreFailure)?;
                if read_only && !path.try_exists().map_err(|_| BridgeError::StoreFailure)? {
                    let mut conn = rusqlite::Connection::open_in_memory()
                        .map_err(|_| BridgeError::StoreFailure)?;
                    Self::usage_schema_v1(&conn, 0)?;
                    conn.pragma_update(None, "query_only", true)
                        .map_err(|_| BridgeError::StoreFailure)?;
                    return f(&mut conn);
                }
                let parent = if read_only {
                    HistoryParent::open(&path)
                } else {
                    HistoryParent::prove(&path)
                }
                .map_err(|_| BridgeError::StoreFailure)?;
                let mut guard = UsageAllocationV1 {
                    parent,
                    path,
                    files: Vec::new(),
                };
                guard.check(!read_only)?;
                allocation = Some(guard);
            }
            let conn = if let Some(guard) = &allocation {
                let flags = if read_only {
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                } else {
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                        | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                };
                rusqlite::Connection::open_with_flags(
                    &guard.path,
                    flags | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )
            } else {
                rusqlite::Connection::open_in_memory()
            }
            .map_err(|_| BridgeError::StoreFailure)?;
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| BridgeError::StoreFailure)?;
            if let Some(guard) = &mut allocation {
                guard.check(false)?;
                if !read_only {
                    // SQLite creates an empty file; restrict it before any
                    // accounting data or schema is written.
                    guard.restrict_permissions()?;
                    guard.check(false)?;
                }
            }
            if !read_only {
                Self::usage_schema_v1(&conn, (self.now_ms)())?;
            }
            *slot = Some(UsageConnectionV1 { conn, allocation });
        }
        let state = slot.as_mut().ok_or(BridgeError::StoreFailure)?;
        if let Some(guard) = &mut state.allocation {
            guard.check(false)?;
        }
        let result = f(&mut state.conn);
        if let Some(guard) = &mut state.allocation {
            guard.check(false)?;
        }
        result
    }
    fn usage_schema_v1(conn: &rusqlite::Connection, started: i64) -> Result<(), BridgeError> {
        conn.execute_batch("PRAGMA journal_mode=PERSIST; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS usage_coverage_v1 (singleton INTEGER PRIMARY KEY CHECK(singleton=1), started_ms INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS usage_attempts_v1 (id TEXT PRIMARY KEY, record_json TEXT NOT NULL);")
            .map_err(|_| BridgeError::StoreFailure)?;
        conn.execute(
            "INSERT OR IGNORE INTO usage_coverage_v1 VALUES(1, ?1)",
            [started],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }
}

impl SqliteStore {
    /// Open an in-memory database (suitable for tests).
    pub fn open_in_memory() -> Result<Self, BridgeError> {
        Self::open_in_memory_with_clock(Arc::new(system_wall_now_ms))
    }

    pub fn open_in_memory_with_clock(now_ms: PersistenceClock) -> Result<Self, BridgeError> {
        let conn = rusqlite::Connection::open_in_memory().map_err(|_| BridgeError::StoreFailure)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(|_| BridgeError::StoreFailure)?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|_| BridgeError::StoreFailure)?;
        let store = Self {
            #[cfg(feature = "recovery-test-hooks")]
            pause_after_rejection: Default::default(),
            recovery: Default::default(),
            conn: Arc::new(Mutex::new(conn)),
            usage_conn: Mutex::new(None),
            history_parent: None,
            now_ms,
            _lock: None,
            history_path: None,
            history_allocation_kind: None,
            history_attempt_lock_dir: None,
            history_attempt_locks: Mutex::new(HashMap::new()),
            configured_history_quarantined: Arc::new(AtomicBool::new(false)),
        };
        store.create_schema()?;
        Ok(store)
    }

    /// Open a file-backed DB, acquiring an exclusive advisory lock on `<path>.lock`.
    /// A second `open` of the same path while the first is held returns a typed
    /// ledger error. SQLite failures retain both primary and extended codes.
    pub fn open(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::open_lifetime_typed(path, None)
    }

    fn open_lifetime_typed(
        path: &std::path::Path,
        history_kind: Option<HistoryAllocationKind>,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::open_lifetime_typed_with_bootstrap(path, history_kind, None)
    }

    fn open_selected_platform_history(
        path: &std::path::Path,
        bootstrap: PlatformHistoryBootstrap,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::open_lifetime_typed_with_bootstrap(
            path,
            Some(HistoryAllocationKind::Platform),
            Some(bootstrap),
        )
    }

    fn open_lifetime_typed_with_bootstrap(
        path: &std::path::Path,
        history_kind: Option<HistoryAllocationKind>,
        bootstrap: Option<PlatformHistoryBootstrap>,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::LedgerUnavailableReason as R;
        use fs2::FileExt;

        ensure_history_write_supported()?;
        if bootstrap.is_none() {
            prevalidate_tagged_history_path(
                path,
                history_kind,
                history_kind == Some(HistoryAllocationKind::Platform),
            )?;
        }
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        if let Some(bootstrap) = bootstrap.as_ref() {
            platform_bootstrap_pause(
                &bootstrap.expected_root,
                PlatformBootstrapPausePoint::AfterBootstrap,
            );
        }
        let canonical_path =
            canonical_history_write_path_with_namespace_guard(path, bootstrap.is_some())?;
        let path = canonical_path.as_path();

        prevalidate_tagged_history_path(
            path,
            history_kind,
            history_kind == Some(HistoryAllocationKind::Platform),
        )?;
        let history_parent = HistoryParent::prove_with_bootstrap(path, bootstrap)?;
        let lock = history_parent.open_file(".lock", true, R::Open, R::ReadOnlyLock)?;
        lock.try_lock_exclusive()
            .map_err(|error| history_lock_error(&error))?;
        let detected_history_kind = if history_kind.is_none() {
            prevalidate_tagged_history_path(path, None, false)?
        } else {
            history_kind
        };
        // `open` is also the configured primary-store opener. If that database
        // already carries the configured history tag, retain the allocation
        // identity so every later mutation keeps configured accounting and
        // colocated-locator requirements. A platform allocation is never
        // adopted implicitly because its opener has additional physical guards.
        let effective_history_kind = match (history_kind, detected_history_kind) {
            (None, Some(HistoryAllocationKind::Configured)) => {
                Some(HistoryAllocationKind::Configured)
            }
            _ => history_kind,
        };
        let (schema_lock, schema_admission) = if effective_history_kind.is_some() {
            let file = history_parent.open_file(".schema.lock", true, R::Open, R::ReadOnlyLock)?;
            file.try_lock_exclusive()
                .map_err(|error| history_lock_error(&error))?;
            let mut schema_admission = None;
            if let Some(expected) = effective_history_kind {
                match prevalidate_tagged_history_path(
                    path,
                    Some(expected),
                    expected == HistoryAllocationKind::Platform,
                )? {
                    Some(actual) => {
                        schema_admission = Some(WritableHistorySchemaAdmission::Tagged(actual));
                    }
                    None if path.exists() => {
                        schema_admission = Some(WritableHistorySchemaAdmission::Untagged(
                            validate_untagged_history_schema_path(path)?,
                        ));
                    }
                    None => {
                        schema_admission = Some(WritableHistorySchemaAdmission::Absent);
                    }
                }
            }
            (Some(file), schema_admission)
        } else {
            (None, None)
        };
        if history_kind == Some(HistoryAllocationKind::Platform) {
            preflight_platform_history_physical_limit(path)?;
            #[cfg(test)]
            platform_open_fail_before_migrating_commit(path)?;
        }
        // Resolve database-file permissions before SQLite can collapse an OS
        // EACCES into CANTOPEN. A file that existed before this open owns its
        // permissions; failure to create a missing file belongs to its parent.
        let _database_file = history_parent.open_file("", true, R::Open, R::ReadOnlyDatabase)?;
        let mut conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| history_error(&error))?;
        if effective_history_kind == Some(HistoryAllocationKind::Configured) {
            conn.authorizer(Some(
                |context: rusqlite::hooks::AuthContext<'_>| match context.action {
                    rusqlite::hooks::AuthAction::Pragma { pragma_name, .. }
                        if pragma_name.eq_ignore_ascii_case("incremental_vacuum") =>
                    {
                        rusqlite::hooks::Authorization::Deny
                    }
                    _ => rusqlite::hooks::Authorization::Allow,
                },
            ))
            .map_err(|error| history_error(&error))?;
        }
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(|error| history_error(&error))?;
        if history_kind.is_none() {
            let mode = conn
                .query_row("PRAGMA journal_mode = WAL", [], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|error| history_error(&error))?;
            if mode != "wal" {
                tracing::warn!(
                    mode = %mode,
                    path = %path.display(),
                    "PRAGMA journal_mode=WAL not honored; continuing without WAL"
                );
            }
            conn.execute_batch("PRAGMA synchronous = NORMAL;")
                .map_err(|error| history_error(&error))?;
        }
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|error| history_error(&error))?;
        #[cfg(unix)]
        {
            set_history_file_permissions(&_database_file, 0o600, R::ReadOnlyDatabase)?;
            set_history_file_permissions(&lock, 0o600, R::ReadOnlyLock)?;
            if let Some(schema_lock) = schema_lock.as_ref() {
                set_history_file_permissions(schema_lock, 0o600, R::ReadOnlyLock)?;
            }
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut sidecar = path.as_os_str().to_os_string();
                sidecar.push(suffix);
                let sidecar = std::path::PathBuf::from(sidecar);
                if sidecar.exists() {
                    set_history_permissions(&sidecar, 0o600, R::ReadOnlyDatabase)?;
                }
            }
        }
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            usage_conn: Mutex::new(None),
            history_parent: Some(history_parent),
            #[cfg(feature = "recovery-test-hooks")]
            pause_after_rejection: Default::default(),
            recovery: Default::default(),
            now_ms: Arc::new(system_wall_now_ms),
            _lock: Some(lock),
            history_path: effective_history_kind.map(|_| path.to_path_buf()),
            history_allocation_kind: effective_history_kind,
            history_attempt_lock_dir: None,
            history_attempt_locks: Mutex::new(HashMap::new()),
            configured_history_quarantined: Arc::new(AtomicBool::new(false)),
        };
        let _admission_lease = if effective_history_kind.is_some() {
            store.acquire_history_admission_lease()?
        } else {
            None
        };
        if history_kind == Some(HistoryAllocationKind::Platform) {
            // Install only the connection-local page ceiling before schema
            // growth. Journal policy follows the durable migrating marker.
            store.configure_history_page_limit()?;
        }
        store
            .create_schema_sqlite(effective_history_kind, schema_admission)
            .map_err(|error| schema_migration_error(&error))?;
        if history_kind == Some(HistoryAllocationKind::Platform) {
            store.configure_history_physical_limit()?;
            #[cfg(test)]
            platform_open_fail_after_physical_verification(path)?;
            store.mark_platform_allocation_ready()?;
        }
        drop(schema_lock);
        Ok(store)
    }

    /// Open the workflow-history allocation inside an explicitly configured shared store.
    /// Configured stores use persisted history-local logical accounting; unrelated
    /// primary tables and SQLite sidecars are outside this allocation.
    pub fn open_shared_history(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::open_lifetime_typed(path, Some(HistoryAllocationKind::Configured))
    }

    /// Open the owner-private platform ledger used when no shared store is
    /// configured. Its process-lifetime lock gives one durable owner, while
    /// whole-file accounting enforces the 128 MiB database-plus-sidecar cap.
    /// Active attempts are intentionally left for coordinator checkpoint-first
    /// reconciliation instead of being interrupted during store construction.
    pub fn open_platform_history(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::open_lifetime_typed(path, Some(HistoryAllocationKind::Platform))
    }

    /// Open a selected workflow-history ledger and collapse raw filesystem/SQLite text
    /// into the closed admission vocabulary.
    pub fn open_history(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::open_history_with_schema_lock_timeout_and_bootstrap(
            path,
            std::time::Duration::from_secs(5),
            None,
        )
    }

    fn open_selected_history(
        path: &std::path::Path,
        bootstrap: PlatformHistoryBootstrap,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::open_history_with_schema_lock_timeout_and_bootstrap(
            path,
            std::time::Duration::from_secs(5),
            Some(bootstrap),
        )
    }

    #[cfg(test)]
    fn open_history_with_schema_lock_timeout(
        path: &std::path::Path,
        schema_lock_timeout: std::time::Duration,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::open_history_with_schema_lock_timeout_and_bootstrap(path, schema_lock_timeout, None)
    }

    fn open_history_with_schema_lock_timeout_and_bootstrap(
        path: &std::path::Path,
        schema_lock_timeout: std::time::Duration,
        bootstrap: Option<PlatformHistoryBootstrap>,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use fs2::FileExt;

        ensure_history_write_supported()?;
        if bootstrap.is_none() {
            prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Platform), true)?;
        }
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        if let Some(bootstrap) = bootstrap.as_ref() {
            platform_bootstrap_pause(
                &bootstrap.expected_root,
                PlatformBootstrapPausePoint::AfterBootstrap,
            );
        }
        let canonical_path =
            canonical_history_write_path_with_namespace_guard(path, bootstrap.is_some())?;
        let path = canonical_path.as_path();

        prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Platform), true)?;
        #[cfg(test)]
        platform_open_after_initial_probe(path)?;

        let history_parent = HistoryParent::prove_with_bootstrap(path, bootstrap)?;
        let schema_lock = history_parent.open_file(".lock", true, R::Open, R::ReadOnlyLock)?;

        let started = std::time::Instant::now();
        loop {
            match schema_lock.try_lock_exclusive() {
                Ok(()) => break,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < schema_lock_timeout =>
                {
                    #[cfg(test)]
                    platform_open_would_block(path);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return Err(LedgerError::new(R::Locked));
                }
                Err(error) => return Err(history_lock_error(&error)),
            }
        }

        let schema_admission = match prevalidate_tagged_history_path(
            path,
            Some(HistoryAllocationKind::Platform),
            true,
        )? {
            Some(actual) => Some(WritableHistorySchemaAdmission::Tagged(actual)),
            None if path.exists() => {
                let schema = validate_untagged_history_schema_path(path)?;
                #[cfg(test)]
                platform_open_pause(path, PlatformOpenPausePoint::WhileUntaggedUnderSchemaLock)?;
                Some(WritableHistorySchemaAdmission::Untagged(schema))
            }
            None => Some(WritableHistorySchemaAdmission::Absent),
        };

        preflight_platform_history_physical_limit(path)?;
        #[cfg(test)]
        platform_open_fail_before_migrating_commit(path)?;

        let attempt_lock_dir = history_parent.open_directory(".attempt-locks")?;
        let _database_file = history_parent.open_file("", true, R::Open, R::ReadOnlyDatabase)?;
        #[cfg(unix)]
        {
            set_history_file_permissions(&_database_file, 0o600, R::ReadOnlyDatabase)?;
            set_history_file_permissions(&schema_lock, 0o600, R::ReadOnlyLock)?;
        }

        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| history_error(&error))?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
            .map_err(|error| history_error(&error))?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            usage_conn: Mutex::new(None),
            #[cfg(feature = "recovery-test-hooks")]
            pause_after_rejection: Default::default(),
            recovery: Default::default(),
            now_ms: Arc::new(system_wall_now_ms),
            _lock: None,
            history_parent: Some(history_parent),
            history_path: Some(path.to_path_buf()),
            history_allocation_kind: Some(HistoryAllocationKind::Platform),
            history_attempt_lock_dir: Some(attempt_lock_dir),
            history_attempt_locks: Mutex::new(HashMap::new()),
            configured_history_quarantined: Arc::new(AtomicBool::new(false)),
        };
        let admission_lease = store.acquire_history_admission_lease()?;
        // The schema lock serializes migration. Only the connection-local page
        // ceiling is installed before the durable migrating marker.
        store.configure_history_page_limit()?;
        store
            .create_schema_sqlite(Some(HistoryAllocationKind::Platform), schema_admission)
            .map_err(|error| schema_migration_error(&error))?;
        #[cfg(test)]
        platform_open_pause(path, PlatformOpenPausePoint::AfterMigratingBeforeReady)?;
        store.configure_history_physical_limit()?;
        #[cfg(test)]
        platform_open_fail_after_physical_verification(path)?;
        store.mark_platform_allocation_ready()?;
        drop(schema_lock);
        drop(admission_lease);

        #[cfg(unix)]
        set_history_sidecar_permissions(path)?;
        store.interrupt_active_sync(system_wall_now_ms(), &[])?;
        Ok(store)
    }

    /// Open an existing history allocation without migration, lock-file creation, or writes.
    pub fn open_history_read_only(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        prevalidate_tagged_history_path(path, None, false)?;
        let canonical_path = canonical_history_path(path)?;
        let path = canonical_path.as_path();
        let kind = prevalidate_tagged_history_path(path, None, false)?.ok_or_else(|| {
            bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::Migration,
            )
        })?;
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| history_error(&error))?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;")
            .map_err(|error| history_error(&error))?;
        conn.prepare(
            "SELECT attempt_id, reservation_json, terminal_json, prompt_acceptance, pinned,
                    task_id, ordinal, started_ms, status, completed_ms
             FROM workflow_attempt_summaries LIMIT 0",
        )
        .map_err(|error| history_migration_error(&error))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            usage_conn: Mutex::new(None),
            history_parent: None,
            #[cfg(feature = "recovery-test-hooks")]
            pause_after_rejection: Default::default(),
            recovery: Default::default(),
            now_ms: Arc::new(system_wall_now_ms),
            _lock: None,
            history_path: Some(path.to_path_buf()),
            history_allocation_kind: Some(kind),
            history_attempt_lock_dir: None,
            history_attempt_locks: Mutex::new(HashMap::new()),
            configured_history_quarantined: Arc::new(AtomicBool::new(false)),
        })
    }
    /// Read a configured allocation selected by configuration. A valid untagged
    /// legacy schema may be inspected without migration or writes.
    pub fn open_configured_history_read_only(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Configured), false)?;
        let canonical_path = canonical_history_path(path)?;
        let path = canonical_path.as_path();
        if prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Configured), false)?
            .is_some()
        {
            return Self::open_history_read_only(path);
        }
        if validate_untagged_history_schema_path(path)?
            == UntaggedHistorySchema::PreHistoryTaskStore
        {
            return Err(bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::Migration,
            ));
        }
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| history_error(&error))?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;")
            .map_err(|error| history_error(&error))?;
        conn.prepare(
            "SELECT attempt_id, reservation_json, terminal_json, prompt_acceptance, pinned,
                    task_id, ordinal, started_ms, status, completed_ms
             FROM workflow_attempt_summaries LIMIT 0",
        )
        .map_err(|error| history_migration_error(&error))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            usage_conn: Mutex::new(None),
            history_parent: None,
            #[cfg(feature = "recovery-test-hooks")]
            pause_after_rejection: Default::default(),
            recovery: Default::default(),
            now_ms: Arc::new(system_wall_now_ms),
            _lock: None,
            history_path: Some(path.to_path_buf()),
            history_allocation_kind: Some(HistoryAllocationKind::Configured),
            history_attempt_lock_dir: None,
            history_attempt_locks: Mutex::new(HashMap::new()),
            configured_history_quarantined: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn open_platform_history_read_only(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Platform), false)?;
        if prevalidate_tagged_history_path(
            &canonical_history_path(path)?,
            Some(HistoryAllocationKind::Platform),
            false,
        )?
        .is_none()
        {
            return Err(bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::Migration,
            ));
        }
        Self::open_history_read_only(path)
    }

    /// Open an existing workflow-history allocation for bounded operator mutations.
    /// This does not migrate, reconcile active rows, or take the configured store's
    /// process-lifetime lock; SQLite's immediate transaction is the pin/unpin
    /// linearization point against concurrent retention.
    pub fn open_history_admin(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::LedgerUnavailableReason as R;

        ensure_history_write_supported()?;
        prevalidate_tagged_history_path(path, None, false)?;
        let canonical_path = canonical_history_write_path(path)?;
        let path = canonical_path.as_path();
        let kind = prevalidate_tagged_history_path(path, None, false)?.ok_or_else(|| {
            bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::Migration,
            )
        })?;
        let history_parent = HistoryParent::prove(path)?;
        let _database_file = history_parent.open_file("", false, R::Open, R::ReadOnlyDatabase)?;
        let mut conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| history_error(&error))?;
        if kind == HistoryAllocationKind::Configured {
            conn.authorizer(Some(
                |context: rusqlite::hooks::AuthContext<'_>| match context.action {
                    rusqlite::hooks::AuthAction::Pragma { pragma_name, .. }
                        if pragma_name.eq_ignore_ascii_case("incremental_vacuum") =>
                    {
                        rusqlite::hooks::Authorization::Deny
                    }
                    _ => rusqlite::hooks::Authorization::Allow,
                },
            ))
            .map_err(|error| history_error(&error))?;
        }
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
            .map_err(|error| history_error(&error))?;
        conn.prepare(
            "SELECT attempt_id, pinned, reservation_json
             FROM workflow_attempt_summaries LIMIT 0",
        )
        .map_err(|error| history_migration_error(&error))?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            usage_conn: Mutex::new(None),
            history_parent: Some(history_parent),
            #[cfg(feature = "recovery-test-hooks")]
            pause_after_rejection: Default::default(),
            recovery: Default::default(),
            now_ms: Arc::new(system_wall_now_ms),
            _lock: None,
            history_path: Some(path.to_path_buf()),
            history_allocation_kind: Some(kind),
            history_attempt_lock_dir: None,
            history_attempt_locks: Mutex::new(HashMap::new()),
            configured_history_quarantined: Arc::new(AtomicBool::new(false)),
        };
        let _admission_lease = store.acquire_history_admission_lease()?;
        {
            let mut conn = store.conn.lock().map_err(|_| {
                bridge_core::workflow_history::LedgerError::new(
                    bridge_core::workflow_history::LedgerUnavailableReason::Io,
                )
            })?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
                .map_err(|error| history_error(&error))?;
            validate_tagged_history_allocation(&tx, kind, false)
                .map_err(|error| schema_migration_error(&error))?;
            tx.commit().map_err(|error| history_error(&error))?;
        }
        store.configure_history_physical_limit()?;
        Ok(store)
    }

    pub fn open_configured_history_admin(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        ensure_history_write_supported()?;
        prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Configured), false)?;
        let canonical_path = canonical_history_write_path(path)?;
        match prevalidate_tagged_history_path(
            &canonical_path,
            Some(HistoryAllocationKind::Configured),
            false,
        )? {
            Some(_) => Self::open_history_admin(&canonical_path),
            None => {
                drop(Self::open_shared_history(&canonical_path)?);
                Self::open_history_admin(&canonical_path)
            }
        }
    }

    pub fn open_platform_history_admin(
        path: &std::path::Path,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        ensure_history_write_supported()?;
        prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Platform), false)?;
        let canonical_path = canonical_history_write_path(path)?;
        if prevalidate_tagged_history_path(
            &canonical_path,
            Some(HistoryAllocationKind::Platform),
            false,
        )?
        .is_none()
        {
            return Err(bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::Migration,
            ));
        }
        Self::open_history_admin(&canonical_path)
    }

    fn open_history_attempt_lock(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::LedgerUnavailableReason as R;

        let directory = self
            .history_attempt_lock_dir
            .as_ref()
            .ok_or_else(|| bridge_core::workflow_history::LedgerError::new(R::Schema))?;
        directory
            .open_lock(id, true)?
            .ok_or_else(|| bridge_core::workflow_history::LedgerError::new(R::Io))
    }

    /// Serialize retention and admission across primary, platform, and live-admin
    /// connections. This dedicated lease is distinct from the configured
    /// primary's lifetime schema lock, so bounded admin pinning remains usable.
    fn acquire_history_admission_lease(
        &self,
    ) -> Result<Option<std::fs::File>, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use fs2::FileExt;

        let Some(parent) = self.history_parent.as_ref() else {
            return Ok(None);
        };
        let file = parent.open_file(".admission.lock", true, R::AdvisoryLockIo, R::ReadOnlyLock)?;
        #[cfg(unix)]
        set_history_file_permissions(&file, 0o600, R::ReadOnlyLock)?;
        let started = std::time::Instant::now();
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(Some(file)),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < std::time::Duration::from_secs(5) =>
                {
                    #[cfg(test)]
                    history_admission_contention_observed(self.history_path.as_deref());
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return Err(LedgerError::new(R::Locked));
                }
                Err(error) => return Err(history_lock_error(&error)),
            }
        }
    }

    fn mark_platform_allocation_ready(
        &self,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Err(LedgerError::new(R::Migration));
        }
        let mut conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| history_error(&error))?;
        let row: Option<(String, String, i64, i64, i64)> = tx
            .query_row(
                "SELECT allocation_kind, allocation_state,
                        charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| history_migration_error(&error))?;
        let Some((kind, state, charged_bytes, slots_used, terminal_rows)) = row else {
            return Err(LedgerError::new(R::Corruption));
        };
        if kind != HistoryAllocationKind::Platform.as_str() {
            return Err(LedgerError::new(R::Migration));
        }
        if charged_bytes != 0 || slots_used != 0 || terminal_rows != 0 {
            return Err(LedgerError::new(R::Corruption));
        }
        match state.as_str() {
            "ready" => {}
            "migrating" => {
                let changed = tx
                    .execute(
                        "UPDATE workflow_history_allocation
                         SET allocation_state='ready'
                         WHERE singleton=1 AND allocation_kind='platform'
                           AND allocation_state='migrating'
                           AND charged_bytes=0 AND slots_used=0 AND terminal_rows=0",
                        [],
                    )
                    .map_err(|error| history_error(&error))?;
                if changed != 1 {
                    return Err(LedgerError::new(R::Corruption));
                }
            }
            _ => return Err(LedgerError::new(R::Migration)),
        }
        tx.commit().map_err(|error| history_error(&error))
    }

    fn configured_allocation_state(
        &self,
        conn: &rusqlite::Connection,
    ) -> Result<Option<(u64, u64, u64)>, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, CONFIGURED_SLOT_CHARGE,
            HISTORY_ATTACHMENT_CHARGE, MAX_CHARGED_BYTES, MAX_TERMINAL_ROWS,
            RETAINED_SUMMARY_CHARGE,
        };

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(None);
        }
        let row: Option<HistoryAllocationRow> = conn
            .query_row(
                "SELECT allocation_kind, allocation_state, accounting_version,
                        byte_limit, slot_limit, summary_charge, attachment_charge,
                        charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| history_error(&error))?;
        let Some((
            kind,
            state,
            version,
            byte_limit,
            slot_limit,
            summary_charge,
            attachment_charge,
            charged_bytes,
            slots_used,
            terminal_rows,
        )) = row
        else {
            return Err(LedgerError::new(R::Migration));
        };
        if kind != HistoryAllocationKind::Configured.as_str()
            || state != "ready"
            || version != 1
            || byte_limit != i64::try_from(MAX_CHARGED_BYTES).unwrap_or(i64::MAX)
            || slot_limit != i64::try_from(MAX_TERMINAL_ROWS).unwrap_or(i64::MAX)
            || summary_charge != i64::try_from(RETAINED_SUMMARY_CHARGE).unwrap_or(i64::MAX)
            || attachment_charge != i64::try_from(HISTORY_ATTACHMENT_CHARGE).unwrap_or(i64::MAX)
        {
            return Err(LedgerError::new(R::Migration));
        }
        let charged_bytes =
            u64::try_from(charged_bytes).map_err(|_| LedgerError::new(R::Corruption))?;
        let slots_used = u64::try_from(slots_used).map_err(|_| LedgerError::new(R::Corruption))?;
        let terminal_rows =
            u64::try_from(terminal_rows).map_err(|_| LedgerError::new(R::Corruption))?;
        if charged_bytes != slots_used.saturating_mul(CONFIGURED_SLOT_CHARGE)
            || charged_bytes > MAX_CHARGED_BYTES
            || slots_used > MAX_TERMINAL_ROWS
            || terminal_rows > slots_used
        {
            return Err(LedgerError::new(R::Corruption));
        }
        Ok(Some((charged_bytes, slots_used, terminal_rows)))
    }

    fn configured_allocation_has_capacity(
        &self,
        conn: &rusqlite::Connection,
    ) -> Result<bool, bridge_core::workflow_history::LedgerError> {
        Ok(self
            .configured_allocation_state(conn)?
            .is_none_or(|(charged, slots, _)| configured_capacity_available(charged, slots)))
    }

    fn debit_configured_slot(
        &self,
        tx: &rusqlite::Transaction<'_>,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, CONFIGURED_SLOT_CHARGE,
        };

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(());
        }
        let changed = tx
            .execute(
                "UPDATE workflow_history_allocation
                 SET charged_bytes=charged_bytes+17408, slots_used=slots_used+1
                 WHERE singleton=1 AND allocation_kind='configured'
                   AND allocation_state='ready' AND accounting_version=1
                   AND byte_limit=134217728 AND slot_limit=100000
                   AND summary_charge=16384 AND attachment_charge=1024
                   AND charged_bytes<=byte_limit-17408 AND slots_used<slot_limit",
                [],
            )
            .map_err(|error| history_error(&error))?;
        if changed == 1 {
            return Ok(());
        }
        match self.configured_allocation_state(tx)? {
            Some((charged, slots, _))
                if charged > 134_217_728u64.saturating_sub(CONFIGURED_SLOT_CHARGE)
                    || slots >= 100_000 =>
            {
                Err(LedgerError::new(R::CapacityProtected))
            }
            Some(_) => Err(LedgerError::new(R::Corruption)),
            None => Err(LedgerError::new(R::Migration)),
        }
    }

    fn credit_configured_slot(
        &self,
        tx: &rusqlite::Transaction<'_>,
        terminal: bool,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(());
        }
        let changed = tx
            .execute(
                "UPDATE workflow_history_allocation
                 SET charged_bytes=charged_bytes-17408, slots_used=slots_used-1,
                     terminal_rows=terminal_rows-?1
                 WHERE singleton=1 AND allocation_kind='configured'
                   AND allocation_state='ready' AND accounting_version=1
                   AND byte_limit=134217728 AND slot_limit=100000
                   AND summary_charge=16384 AND attachment_charge=1024
                   AND charged_bytes>=17408 AND slots_used>=1
                   AND terminal_rows>=?1",
                rusqlite::params![i64::from(terminal)],
            )
            .map_err(|error| history_error(&error))?;
        if changed == 1 {
            Ok(())
        } else {
            self.configured_allocation_state(tx)?;
            Err(LedgerError::new(R::Corruption))
        }
    }

    fn increment_configured_terminal_rows(
        &self,
        tx: &rusqlite::Transaction<'_>,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(());
        }
        let changed = tx
            .execute(
                "UPDATE workflow_history_allocation
                 SET terminal_rows=terminal_rows+1
                 WHERE singleton=1 AND allocation_kind='configured'
                   AND allocation_state='ready' AND accounting_version=1
                   AND byte_limit=134217728 AND slot_limit=100000
                   AND summary_charge=16384 AND attachment_charge=1024
                   AND terminal_rows<slots_used",
                [],
            )
            .map_err(|error| history_error(&error))?;
        if changed == 1 {
            Ok(())
        } else {
            self.configured_allocation_state(tx)?;
            Err(LedgerError::new(R::Corruption))
        }
    }

    fn remove_history_attempt_lock_file(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        let Some(directory) = self.history_attempt_lock_dir.as_ref() else {
            return Ok(());
        };
        directory.unlink_stale(id)
    }

    /// Acquire a process-lifetime lease before exposing an active platform row.
    /// The configured primary store returns false because its database-wide lease
    /// already proves that every active row belongs to this process.
    fn acquire_history_attempt_lease(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<bool, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use fs2::FileExt;

        if self.history_attempt_lock_dir.is_none() {
            return Ok(false);
        }
        let mut leases = self
            .history_attempt_locks
            .lock()
            .map_err(|_| LedgerError::new(R::Io))?;
        if leases.contains_key(id.as_str()) {
            return Err(LedgerError::new(R::Collision));
        }
        let file = self.open_history_attempt_lock(id)?;
        file.try_lock_exclusive().map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                // The schema lease uses locked; contention for this exact
                // high-entropy attempt identity is an identity collision.
                LedgerError::new(R::Collision)
            } else {
                history_lock_error(&error)
            }
        })?;
        leases.insert(id.as_str().to_owned(), file);
        Ok(true)
    }

    fn release_history_attempt_lease(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let lease = self
            .history_attempt_locks
            .lock()
            .map_err(|_| LedgerError::new(R::Io))?
            .remove(id.as_str());
        let Some(directory) = self.history_attempt_lock_dir.as_ref() else {
            return Ok(());
        };
        if let Some(lease) = lease.as_ref() {
            directory.unlink_exact(id, lease)
        } else {
            directory.unlink_stale(id)
        }
    }

    /// Probe whether an active platform row's owning process is gone. A held
    /// advisory lock is positive live-owner evidence, so reconciliation skips it.
    fn acquire_reconciliation_lease(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<Option<std::fs::File>, bridge_core::workflow_history::LedgerError> {
        use fs2::FileExt;

        if self.history_attempt_lock_dir.is_none() {
            return Ok(None);
        }
        if self
            .history_attempt_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(id.as_str())
        {
            return Ok(None);
        }
        let file = self.open_history_attempt_lock(id)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(history_lock_error(&error)),
        }
    }

    fn interrupt_active_sync(
        &self,
        completed_ms: i64,
        excluded: &[bridge_core::ids::AttemptId],
    ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            AttemptTerminal, LedgerError, LedgerUnavailableReason as R, NodeCounts,
        };

        if completed_ms <= 0 {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let excluded = excluded
            .iter()
            .map(bridge_core::ids::AttemptId::as_str)
            .collect::<HashSet<_>>();
        let concurrent_platform = self.history_attempt_lock_dir.is_some();
        let mut reconciled = 0u64;

        loop {
            let committed = self.with_serialized_history_write(|conn, wal_reset_proven| {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|error| history_error(&error))?;
                let active = {
                    let mut statement = tx
                        .prepare(
                            "SELECT attempt_id, prompt_acceptance, length(terminal_reserve),
                                cleanup_pending
                         FROM workflow_attempt_summaries
                         WHERE status='active' ORDER BY attempt_id",
                        )
                        .map_err(|error| history_error(&error))?;
                    let rows = statement
                        .query_map([], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<i64>>(2)?,
                                row.get::<_, i64>(3)?,
                            ))
                        })
                        .map_err(|error| history_error(&error))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|error| history_error(&error))?
                };

                let mut candidate = None;
                for (attempt_id, prompt_acceptance, terminal_reserve, cleanup_pending) in active {
                    if history_persisted_bool(cleanup_pending)? {
                        return Err(LedgerError::new(R::Corruption));
                    }
                    let parsed = bridge_core::ids::AttemptId::parse(attempt_id)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    if excluded.contains(parsed.as_str()) {
                        continue;
                    }
                    if !concurrent_platform {
                        candidate = Some((parsed, prompt_acceptance, terminal_reserve, None));
                        break;
                    }
                    if let Some(lease) = self.acquire_reconciliation_lease(&parsed)? {
                        candidate =
                            Some((parsed, prompt_acceptance, terminal_reserve, Some(lease)));
                        break;
                    }
                }

                let Some((attempt_id, prompt_acceptance, terminal_reserve, lease)) = candidate
                else {
                    tx.commit().map_err(|error| history_error(&error))?;
                    return Ok(None);
                };
                let configured_v2_mutation = self.begin_configured_v2_mutation(
                    &tx,
                    vec![ConfiguredV2TicketKey::attempt(
                        &attempt_id,
                        crate::history_accounting::MutationKindV2::BootReconciliation,
                        0,
                    )],
                    wal_reset_proven,
                )?;
                let mut retire = vec![
                    ConfiguredV2TicketKey::attempt(
                        &attempt_id,
                        crate::history_accounting::MutationKindV2::AttemptTerminal,
                        0,
                    ),
                    ConfiguredV2TicketKey::attempt(
                        &attempt_id,
                        crate::history_accounting::MutationKindV2::PromptAcceptance,
                        0,
                    ),
                    ConfiguredV2TicketKey::attempt(
                        &attempt_id,
                        crate::history_accounting::MutationKindV2::CleanupSettlement,
                        0,
                    ),
                ];
                let (node_counts, policy_trigger_json) = if let Some(evidence) =
                    load_structured_history_evidence(&tx, &attempt_id)?
                {
                    use bridge_core::execution_policy::{
                        NodeCleanupDispositionV1, NodeCleanupV1, NodePrimaryDispositionV1,
                        NodeTerminalV1, EXECUTION_POLICY_SCHEMA_V1,
                    };

                    let committed = evidence
                        .node_terminals
                        .iter()
                        .map(|terminal| terminal.node.clone())
                        .collect::<HashSet<_>>();
                    retire.extend(evidence.reservation.nodes.iter().map(|admitted| {
                        ConfiguredV2TicketKey::attempt(
                            &attempt_id,
                            crate::history_accounting::MutationKindV2::NodeTerminal,
                            admitted.sorted_ordinal,
                        )
                    }));
                    let trigger_ticket: Option<i64> = tx
                        .query_row(
                            "SELECT state FROM workflow_history_mutation_reserve
                             WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=0",
                            rusqlite::params![
                                attempt_id.as_str(),
                                crate::history_accounting::MutationKindV2::TriggerBarrier.code(),
                            ],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|error| history_error(&error))?;
                    if trigger_ticket.is_some() {
                        retire.push(ConfiguredV2TicketKey::attempt(
                            &attempt_id,
                            crate::history_accounting::MutationKindV2::TriggerBarrier,
                            0,
                        ));
                    }
                    let placeholder = bridge_core::workflow_history::node_terminal_placeholder_v1();
                    let interrupted = NodeTerminalV1 {
                        schema_version: EXECUTION_POLICY_SCHEMA_V1,
                        primary: NodePrimaryDispositionV1::InterruptedLegacy,
                        cleanup: NodeCleanupV1 {
                            disposition: NodeCleanupDispositionV1::UnknownLegacy,
                            duration_ms: 0,
                        },
                        cause: None,
                        prompt_may_have_been_accepted: prompt_acceptance != "not_dispatched",
                        degraded_ancestry: false,
                        policy_trigger_id: None,
                    };
                    let interrupted_json = String::from_utf8(
                        interrupted
                            .encode_canonical()
                            .map_err(|_| LedgerError::new(R::Corruption))?,
                    )
                    .map_err(|_| LedgerError::new(R::Corruption))?;
                    for admitted in &evidence.reservation.nodes {
                        if committed.contains(&admitted.node) {
                            continue;
                        }
                        let changed = tx
                            .execute(
                                "UPDATE workflow_attempt_node_terminals
                                 SET terminal_json=?3
                                 WHERE attempt_id=?1 AND node_id=?2 AND terminal_json=?4
                                   AND terminal_reserve=2048",
                                rusqlite::params![
                                    attempt_id.as_str(),
                                    admitted.node.as_str(),
                                    interrupted_json,
                                    placeholder
                                ],
                            )
                            .map_err(|error| history_error(&error))?;
                        if changed != 1 {
                            return Err(LedgerError::new(R::Corruption));
                        }
                    }
                    let complete = load_structured_history_evidence(&tx, &attempt_id)?
                        .ok_or_else(|| LedgerError::new(R::Corruption))?;
                    if complete.node_terminals.len()
                        != complete.reservation.expected_node_count as usize
                    {
                        return Err(LedgerError::new(R::Corruption));
                    }
                    validate_structured_history_coherence(&attempt_id, &complete, false)?;
                    (
                        structured_history_node_counts(&complete)?,
                        complete.policy_trigger_json,
                    )
                } else {
                    (NodeCounts::default(), None)
                };
                let terminal = AttemptTerminal {
                    completed_ms,
                    work_ms: 0,
                    end_to_end_ms: 0,
                    queue_ms: 0,
                    cancellation_ms: 0,
                    cleanup_ms: 0,
                    finalization_ms: 0,
                    outcome: "interrupted".into(),
                    terminal_reason: "process_restart".into(),
                    producer_terminal: "unknown".into(),
                    final_message: "unknown".into(),
                    process_liveness: "exited".into(),
                    terminal_evidence_capability: "unsupported".into(),
                    terminal_evidence_version: "none".into(),
                    terminal_evidence_source: "none".into(),
                    terminal_evidence_complete: false,
                    terminal_evidence_counts: Default::default(),
                    degraded: true,
                    prompt_acceptance,
                    cleanup_disposition: "unknown".into(),
                    node_counts,
                    policy_trigger_json,
                    phase_durations: Vec::new(),
                    telemetry_complete: false,
                    monotonic_clock: false,
                };
                let json =
                    serde_json::to_string(&terminal).map_err(|_| LedgerError::new(R::Schema))?;
                let terminal_reserve = terminal_reserve
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| LedgerError::new(R::Corruption))?
                    .unwrap_or(0);
                let growth = u64::try_from(json.len())
                    .unwrap_or(u64::MAX)
                    .saturating_sub(terminal_reserve);
                self.ensure_terminal_rewrite_headroom(&tx)?;
                if !self.history_growth_fits(&tx, growth)? {
                    return Err(LedgerError::new(R::CapacityProtected));
                }
                let changed = tx
                    .execute(
                        "UPDATE workflow_attempt_summaries SET status='terminal', completed_ms=?2,
                     outcome='interrupted', degraded=1, producer_terminal='unknown',
                     final_message='unknown', process_liveness='exited',
                     terminal_evidence_capability='unsupported',
                     terminal_evidence_version='none', terminal_evidence_source='none',
                     terminal_evidence_complete=0, telemetry_complete=0,
                     terminal_json=?3, cleanup_pending=0, terminal_reserve=NULL
                     WHERE attempt_id=?1 AND status='active' AND cleanup_pending=0",
                        rusqlite::params![attempt_id.as_str(), completed_ms, json],
                    )
                    .map_err(|error| history_error(&error))?;
                if changed != 1 {
                    return Err(LedgerError::new(R::Io));
                }
                if configured_v2_mutation.is_some() {
                    self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &retire)?;
                } else {
                    self.increment_configured_terminal_rows(&tx)?;
                }
                self.ensure_terminal_rewrite_headroom(&tx)?;
                #[cfg(test)]
                history_mutation_failpoint(
                    self.history_path.as_deref(),
                    &attempt_id,
                    HistoryMutationFailpointKind::RecoveryIo,
                )?;
                tx.commit().map_err(|error| history_error(&error))?;
                Ok(Some((attempt_id, lease)))
            })?;
            let Some((attempt_id, lease)) = committed else {
                break;
            };
            let cleanup = if let (Some(directory), Some(lease)) =
                (self.history_attempt_lock_dir.as_ref(), lease.as_ref())
            {
                directory.unlink_exact(&attempt_id, lease)
            } else {
                Ok(())
            };
            if let Err(error) = cleanup {
                tracing::warn!(
                    attempt = attempt_id.as_str(),
                    reason = error.reason.as_str(),
                    "active-attempt reconciliation committed; stale lease-file cleanup deferred"
                );
            }
            reconciled = reconciled.saturating_add(1);
            self.checkpoint_after_committed_history_mutation("interrupt_active");
        }

        Ok(reconciled)
    }

    fn checked_history_file_bytes(
        &self,
    ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::LedgerUnavailableReason as R;

        let Some(path) = self.history_path.as_ref() else {
            return Ok(0);
        };
        let mut total = std::fs::metadata(path)
            .map(|meta| meta.len())
            .map_err(|error| history_io_error_with_permission(&error, R::Io, R::Permission))?;
        for suffix in ["-wal", "-journal", "-shm"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            match std::fs::metadata(std::path::PathBuf::from(sidecar)) {
                Ok(meta) => total = total.saturating_add(meta.len()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(history_io_error_with_permission(
                        &error,
                        R::Io,
                        R::Permission,
                    ));
                }
            }
        }
        Ok(total)
    }

    fn history_growth_fits(
        &self,
        conn: &rusqlite::Connection,
        requested_bytes: u64,
    ) -> Result<bool, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, MAX_CHARGED_BYTES,
        };

        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Ok(true);
        }
        let physical_bytes = self.checked_history_file_bytes()?;
        if physical_bytes > MAX_CHARGED_BYTES {
            return Ok(false);
        }
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let freelist_count: i64 = conn
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let page_size = u64::try_from(page_size).map_err(|_| LedgerError::new(R::Corruption))?;
        let freelist_count =
            u64::try_from(freelist_count).map_err(|_| LedgerError::new(R::Corruption))?;
        if page_size == 0 {
            return Err(LedgerError::new(R::Corruption));
        }
        let reusable_bytes = page_size.saturating_mul(freelist_count);
        // Rollback-journal transactions may write page images even when the
        // main file reuses existing pages. MEMORY/OFF modes have no disk
        // journal; every disk-backed mode retains the worst-case transaction
        // reserve established by configure_history_physical_limit.
        let disk_journal_headroom = match journal_mode.to_ascii_lowercase().as_str() {
            "memory" | "off" => 0,
            _ => HISTORY_DISK_TRANSACTION_HEADROOM_BYTES,
        };
        let physical_expansion = requested_bytes.saturating_sub(reusable_bytes);
        Ok(physical_bytes
            .saturating_add(physical_expansion)
            .saturating_add(disk_journal_headroom)
            <= MAX_CHARGED_BYTES)
    }

    /// Keep a small proven-reusable page pool so replacing an active row's
    /// fixed terminal reservation cannot grow the main file by a B-tree split
    /// after live sidecars have consumed the remaining aggregate headroom.
    ///
    /// The empty scratch table is allocation-only: the insert and delete occur
    /// in the caller's transaction, and the postcondition is expressed solely
    /// as SQLite's durable freelist count.
    fn ensure_terminal_rewrite_headroom(
        &self,
        conn: &rusqlite::Connection,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, MAX_TERMINAL_JSON_BYTES,
        };

        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Ok(());
        }
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let page_size = u64::try_from(page_size).map_err(|_| LedgerError::new(R::Corruption))?;
        if page_size == 0 {
            return Err(LedgerError::new(R::Corruption));
        }
        let required_bytes = u64::try_from(MAX_TERMINAL_JSON_BYTES)
            .map_err(|_| LedgerError::new(R::Schema))?
            .saturating_add(page_size.saturating_mul(2));
        let required_pages = required_bytes.div_ceil(page_size);
        let freelist_pages: i64 = conn
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let freelist_pages =
            u64::try_from(freelist_pages).map_err(|_| LedgerError::new(R::Corruption))?;
        if freelist_pages >= required_pages {
            return Ok(());
        }

        let occupied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_history_rewrite_reserve",
                [],
                |row| row.get(0),
            )
            .map_err(|error| history_error(&error))?;
        if occupied != 0 {
            return Err(LedgerError::new(R::Corruption));
        }
        // Two extra pages cover the scratch row's local payload and B-tree
        // balancing while the deleted overflow pages form the reusable pool.
        let provision_bytes = required_pages.saturating_add(2).saturating_mul(page_size);
        if !self.history_growth_fits(conn, provision_bytes)? {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        let provision_bytes =
            i64::try_from(provision_bytes).map_err(|_| LedgerError::new(R::Schema))?;
        let inserted = conn
            .execute(
                "INSERT INTO workflow_history_rewrite_reserve(singleton, reserve)
                 VALUES(1, zeroblob(?1))",
                rusqlite::params![provision_bytes],
            )
            .map_err(|error| history_error(&error))?;
        let deleted = conn
            .execute(
                "DELETE FROM workflow_history_rewrite_reserve WHERE singleton=1",
                [],
            )
            .map_err(|error| history_error(&error))?;
        if inserted != 1 || deleted != 1 {
            return Err(LedgerError::new(R::Corruption));
        }
        let freelist_pages: i64 = conn
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        if u64::try_from(freelist_pages).map_err(|_| LedgerError::new(R::Corruption))?
            < required_pages
        {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        Ok(())
    }

    #[cfg(test)]
    fn live_history_file_bytes(&self) -> u64 {
        self.checked_history_file_bytes()
            .expect("test history size remains readable")
    }

    /// Test helper: check if PRAGMA foreign_keys is enabled on this connection.
    #[cfg(test)]
    fn foreign_keys_on(&self) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        let flag: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        Ok(flag != 0)
    }

    /// Test helper: delete a task row directly (used to verify ON DELETE CASCADE).
    #[cfg(test)]
    fn delete_for_test(&self, task: &TaskId) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM tasks WHERE id=?1",
            rusqlite::params![task.as_str()],
        )?;
        Ok(())
    }

    fn create_schema(&self) -> Result<(), BridgeError> {
        self.create_schema_sqlite(None, None)
            .map_err(|_| BridgeError::StoreFailure)
    }

    fn create_schema_sqlite(
        &self,
        allocation_kind: Option<HistoryAllocationKind>,
        schema_admission: Option<WritableHistorySchemaAdmission>,
    ) -> Result<(), SchemaMigrationError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(SchemaMigrationError::Sqlite)?;
        if allocation_kind == Some(HistoryAllocationKind::Configured) {
            crate::history_accounting::validate_auto_vacuum(&tx)
                .map_err(accounting_validation_error)?;
            crate::history_accounting::journal_regime(&tx).map_err(accounting_validation_error)?;
            crate::history_accounting::validate_only_main_writable_database(&tx)
                .map_err(accounting_validation_error)?;
        }
        if let Some(schema_admission) = schema_admission {
            match schema_admission {
                WritableHistorySchemaAdmission::Tagged(expected) => {
                    validate_tagged_history_allocation(
                        &tx,
                        expected,
                        expected == HistoryAllocationKind::Platform,
                    )?;
                }
                WritableHistorySchemaAdmission::Untagged(expected) => {
                    let actual = validate_untagged_history_schema(&tx)?;
                    if actual != expected {
                        return Err(SchemaMigrationError::Validation(
                            MigrationValidationError::Corruption,
                        ));
                    }
                }
                WritableHistorySchemaAdmission::Absent => {
                    let actual = sqlite_schema_fingerprint(&tx)?;
                    if !actual.objects.is_empty() || !actual.tables.is_empty() {
                        return Err(SchemaMigrationError::Validation(
                            MigrationValidationError::Corruption,
                        ));
                    }
                }
            }
        }
        let allocation_table_preexisting = history_allocation_table_exists(&tx)?;
        if let Some(kind) = allocation_kind {
            if allocation_table_preexisting {
                validate_tagged_history_allocation(
                    &tx,
                    kind,
                    kind == HistoryAllocationKind::Platform,
                )?;
            }
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                task_id TEXT PRIMARY KEY,
                session_id TEXT,
                pending_request_id TEXT,
                pending_kind TEXT,
                created_at INTEGER NOT NULL DEFAULT 0,
                peer_task_id TEXT,
                cancel_requested INTEGER NOT NULL DEFAULT 0,
                fanout INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS tasks (
                id         TEXT PRIMARY KEY,
                workflow   TEXT NOT NULL,
                status     TEXT NOT NULL,
                result     TEXT,
                error      TEXT,
                created_ms INTEGER NOT NULL,
                updated_ms INTEGER NOT NULL,
                last_artifact_ms INTEGER,
                artifacts_purged_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_tasks_updated ON tasks(updated_ms);
            CREATE TABLE IF NOT EXISTS task_attempt_locators (
                task_id TEXT PRIMARY KEY,
                locator_json TEXT NOT NULL,
                FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS attempt_identities (
                attempt_id TEXT PRIMARY KEY,
                execution_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                task_id TEXT,
                owner_surface TEXT NOT NULL,
                history_disposition INTEGER NOT NULL DEFAULT 0
                    CHECK(history_disposition IN (0, 1, 2)),
                history_unavailable_reason TEXT,
                CHECK((history_disposition=2 AND history_unavailable_reason IS NOT NULL
                       AND length(history_unavailable_reason) BETWEEN 1 AND 64)
                   OR (history_disposition IN (0, 1) AND history_unavailable_reason IS NULL)),
                UNIQUE(execution_id, ordinal)
            );
            CREATE INDEX IF NOT EXISTS idx_attempt_identities_task
                ON attempt_identities(task_id, ordinal);
            CREATE TABLE IF NOT EXISTS task_node_checkpoints (
                task_id   TEXT NOT NULL,
                node_id   TEXT NOT NULL,
                output    TEXT NOT NULL,
                ok        INTEGER NOT NULL,
                ts        INTEGER NOT NULL,
                usage_json TEXT,
                PRIMARY KEY (task_id, node_id),
                FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS task_candidate_progress_v1 (
                task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                node_id TEXT NOT NULL,
                progress_json TEXT NOT NULL,
                PRIMARY KEY (task_id, node_id)
            );
            CREATE TABLE IF NOT EXISTS task_node_starts (
                task_id TEXT NOT NULL,
                node_id TEXT NOT NULL,
                seq     INTEGER NOT NULL,
                ts      INTEGER NOT NULL,
                PRIMARY KEY (task_id, node_id),
                FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS task_node_terminals_v3 (
                task_id TEXT NOT NULL,
                attempt_id TEXT NOT NULL,
                node_id TEXT NOT NULL,
                resource_flight_id TEXT NOT NULL,
                primary_json TEXT NOT NULL,
                cleanup_json TEXT NOT NULL,
                primary_seq INTEGER,
                cleanup_seq INTEGER,
                PRIMARY KEY (task_id, attempt_id, node_id),
                FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS task_v3_atomic_admissions (task_id TEXT NOT NULL, attempt_id TEXT NOT NULL, workflow_snapshot_json TEXT NOT NULL, roster_json TEXT NOT NULL, PRIMARY KEY (task_id, attempt_id), FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE, FOREIGN KEY (attempt_id) REFERENCES attempt_identities(attempt_id) ON DELETE CASCADE);
            CREATE TABLE IF NOT EXISTS task_journal (
                task_id    TEXT NOT NULL,
                seq        INTEGER NOT NULL,
                event_json TEXT NOT NULL,
                PRIMARY KEY (task_id, seq),
                FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS turn_log (
                turn_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                task_id TEXT,
                workflow TEXT,
                node TEXT,
                attempt INTEGER NOT NULL,
                agent TEXT NOT NULL,
                model TEXT,
                effort TEXT,
                mode TEXT,
                prompt_id TEXT,
                started_ms INTEGER,
                completed_ms INTEGER,
                latency_ms INTEGER,
                ttft_ms INTEGER,
                outcome TEXT,
                failure_class TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                thought_tokens INTEGER,
                cached_read_tokens INTEGER,
                cached_write_tokens INTEGER,
                cost_amount REAL,
                cost_currency TEXT,
                traceparent TEXT,
                usage_finalized_ms INTEGER,
                usage_finalization_kind TEXT NOT NULL DEFAULT 'pending',
                total_tokens INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_turn_log_completed ON turn_log(completed_ms);
            CREATE INDEX IF NOT EXISTS idx_turn_log_task ON turn_log(task_id, node);
            CREATE INDEX IF NOT EXISTS idx_turn_log_eval ON turn_log(prompt_id, model, effort);
            CREATE TABLE IF NOT EXISTS workflow_attempt_summaries (
                attempt_id TEXT PRIMARY KEY,
                execution_id TEXT NOT NULL,
                parent_attempt_id TEXT,
                ordinal INTEGER NOT NULL,
                task_id TEXT,
                workflow TEXT NOT NULL,
                task_class TEXT NOT NULL,
                surface TEXT NOT NULL,
                policy TEXT NOT NULL,
                workload_fingerprint TEXT NOT NULL,
                workload_fingerprint_complete INTEGER NOT NULL DEFAULT 0,
                started_ms INTEGER NOT NULL,
                completed_ms INTEGER,
                status TEXT NOT NULL,
                prompt_acceptance TEXT NOT NULL DEFAULT 'not_dispatched',
                producer_terminal TEXT NOT NULL DEFAULT 'unknown',
                final_message TEXT NOT NULL DEFAULT 'unknown',
                process_liveness TEXT NOT NULL DEFAULT 'unknown',
                terminal_evidence_capability TEXT NOT NULL DEFAULT 'unsupported',
                terminal_evidence_version TEXT NOT NULL DEFAULT 'none',
                terminal_evidence_source TEXT NOT NULL DEFAULT 'none',
                terminal_evidence_complete INTEGER NOT NULL DEFAULT 0,
                telemetry_complete INTEGER NOT NULL DEFAULT 0,
                outcome TEXT,
                degraded INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
                cleanup_pending INTEGER NOT NULL DEFAULT 0
                    CHECK(cleanup_pending IN (0,1)),
                charged_bytes INTEGER NOT NULL,
                reservation_json TEXT NOT NULL,
                terminal_json TEXT,
                terminal_reserve BLOB,
                evidence_schema_version INTEGER NOT NULL DEFAULT 0
                    CHECK(evidence_schema_version IN (0,1,3)),
                structured_reservation_json TEXT,
                controls_json TEXT,
                controls_fingerprint TEXT,
                expected_node_count INTEGER,
                policy_trigger_json TEXT
            );
            CREATE TABLE IF NOT EXISTS workflow_history_attachment (
                attempt_id TEXT PRIMARY KEY,
                charged_bytes INTEGER NOT NULL CHECK(charged_bytes=1024),
                activity_json TEXT,
                activity_overflow INTEGER NOT NULL DEFAULT 0
                    CHECK(activity_overflow IN (0,1)),
                FOREIGN KEY (attempt_id) REFERENCES workflow_attempt_summaries(attempt_id)
                    ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS workflow_history_allocation (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                allocation_kind TEXT NOT NULL
                    CHECK(allocation_kind IN ('configured','platform')),
                allocation_state TEXT NOT NULL
                    CHECK(allocation_state IN ('migrating','ready')),
                accounting_version INTEGER NOT NULL CHECK(accounting_version=1),
                byte_limit INTEGER NOT NULL CHECK(byte_limit=134217728),
                slot_limit INTEGER NOT NULL CHECK(slot_limit=100000),
                summary_charge INTEGER NOT NULL CHECK(summary_charge=16384),
                attachment_charge INTEGER NOT NULL CHECK(attachment_charge=1024),
                charged_bytes INTEGER NOT NULL CHECK(charged_bytes>=0 AND charged_bytes<=byte_limit),
                slots_used INTEGER NOT NULL CHECK(slots_used>=0 AND slots_used<=slot_limit),
                terminal_rows INTEGER NOT NULL
                    CHECK(terminal_rows>=0 AND terminal_rows<=slots_used),
                CHECK(
                    (allocation_kind='configured'
                     AND charged_bytes=slots_used*(summary_charge+attachment_charge))
                    OR
                    (allocation_kind='platform' AND charged_bytes=0
                     AND slots_used=0 AND terminal_rows=0)
                )
            );
            CREATE TABLE IF NOT EXISTS workflow_history_rewrite_reserve (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                reserve BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS workflow_history_mutation_reserve (
                attempt_id TEXT NOT NULL
                    CHECK(length(attempt_id) BETWEEN 1 AND 64),
                mutation_kind INTEGER NOT NULL CHECK(mutation_kind BETWEEN 2 AND 12),
                ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 4294967295),
                reserve BLOB NOT NULL CHECK(typeof(reserve)='blob' AND length(reserve)=8),
                state INTEGER NOT NULL CHECK(state IN (2,3,4)),
                PRIMARY KEY(attempt_id, mutation_kind, ordinal)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS workflow_attempt_node_terminals (
                attempt_id TEXT NOT NULL,
                node_id TEXT NOT NULL,
                terminal_json TEXT NOT NULL,
                terminal_reserve INTEGER NOT NULL CHECK(terminal_reserve=2048),
                PRIMARY KEY(attempt_id, node_id),
                FOREIGN KEY(attempt_id) REFERENCES workflow_attempt_summaries(attempt_id)
                    ON DELETE CASCADE
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS workflow_attempt_node_primaries_v3 (
                attempt_id TEXT NOT NULL,
                node_id TEXT NOT NULL,
                primary_json TEXT NOT NULL,
                primary_reserve INTEGER NOT NULL CHECK(primary_reserve=1536),
                PRIMARY KEY(attempt_id, node_id),
                FOREIGN KEY(attempt_id) REFERENCES workflow_attempt_summaries(attempt_id)
                    ON DELETE CASCADE
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS workflow_attempt_node_cleanups_v2 (
                attempt_id TEXT NOT NULL,
                node_id TEXT NOT NULL,
                cleanup_json TEXT NOT NULL,
                cleanup_reserve INTEGER NOT NULL CHECK(cleanup_reserve=2048),
                PRIMARY KEY(attempt_id, node_id),
                FOREIGN KEY(attempt_id) REFERENCES workflow_attempt_summaries(attempt_id)
                    ON DELETE CASCADE
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS idx_workflow_attempt_terminal
                ON workflow_attempt_summaries(status, completed_ms, pinned);
            CREATE UNIQUE INDEX IF NOT EXISTS idx_workflow_attempt_execution_ordinal
                ON workflow_attempt_summaries(execution_id, ordinal);
            CREATE UNIQUE INDEX IF NOT EXISTS idx_workflow_attempt_parent
                ON workflow_attempt_summaries(parent_attempt_id) WHERE parent_attempt_id IS NOT NULL;
            CREATE TABLE IF NOT EXISTS harvest_raw_records_v1 (
                audit_id                 TEXT PRIMARY KEY NOT NULL,
                task_id                  TEXT NOT NULL,
                run_id                   TEXT NOT NULL,
                node_id                  TEXT NOT NULL,
                attempt_id               INTEGER NOT NULL
                                             CHECK (attempt_id >= 0 AND attempt_id <= 4294967295),
                turn_id                  TEXT NOT NULL,
                backend_id               TEXT NOT NULL,
                producer_id              TEXT NOT NULL,
                declared_capability_json TEXT NOT NULL,
                raw_body                 TEXT NOT NULL,
                raw_len_bytes            INTEGER NOT NULL CHECK (raw_len_bytes >= 0),
                raw_body_sha256          BLOB NOT NULL CHECK (length(raw_body_sha256) = 32),
                prefix_attestation_json  TEXT NOT NULL,
                provenance_sha256        BLOB NOT NULL CHECK (length(provenance_sha256) = 32),
                created_at_ms            INTEGER NOT NULL,
                UNIQUE (run_id, node_id, attempt_id, turn_id)
            );
            CREATE TABLE IF NOT EXISTS harvest_sanitization_decisions_v1 (
                audit_id                     TEXT PRIMARY KEY NOT NULL,
                mode                         TEXT NOT NULL
                                                 CHECK (mode IN ('off', 'attested_prefix_v1')),
                decision                     TEXT NOT NULL
                                                 CHECK (decision IN (
                                                     'kept_off',
                                                     'kept_no_attestation',
                                                     'kept_invalid_attestation',
                                                     'kept_suspicious_attestation',
                                                     'kept_zero_prefix',
                                                     'cut_attested'
                                                 )),
                reason                       TEXT,
                node_id                      TEXT NOT NULL,
                producer_id                  TEXT NOT NULL,
                issuer_id                    TEXT,
                raw_body_sha256              BLOB NOT NULL CHECK (length(raw_body_sha256) = 32),
                effective_body_sha256        BLOB NOT NULL CHECK (length(effective_body_sha256) = 32),
                raw_len_bytes                INTEGER NOT NULL CHECK (raw_len_bytes >= 0),
                effective_len_bytes          INTEGER NOT NULL CHECK (effective_len_bytes >= 0),
                cut_byte_offset              INTEGER CHECK (cut_byte_offset >= 0),
                provenance_sha256            BLOB NOT NULL CHECK (length(provenance_sha256) = 32),
                suspicious_threshold_percent INTEGER NOT NULL
                                                 CHECK (suspicious_threshold_percent = 90),
                created_at_ms                INTEGER NOT NULL,
                FOREIGN KEY (audit_id)
                    REFERENCES harvest_raw_records_v1(audit_id)
                    ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS harvest_raw_records_v1_task_idx
                ON harvest_raw_records_v1(task_id, created_at_ms, audit_id);
            CREATE INDEX IF NOT EXISTS harvest_raw_records_v1_attempt_idx
                ON harvest_raw_records_v1(run_id, node_id, attempt_id, turn_id);
            ",
        )?;
        migrate_tasks_columns(&tx)?;
        migrate_workflow_history_columns(&tx)?;
        migrate_attempt_identity_disposition(&tx)?;
        migrate_attempt_identity_authority(&tx)?;
        migrate_history_allocation(&tx, allocation_kind)?;
        if let Some(kind) = allocation_kind {
            validate_tagged_history_allocation(&tx, kind, kind == HistoryAllocationKind::Platform)?;
        }
        if allocation_kind.is_none() && !allocation_table_preexisting {
            tx.execute_batch("DROP TABLE workflow_history_allocation;")?;
        }
        #[cfg(test)]
        configured_migration_fail_before_commit(
            self.history_path.as_deref(),
            allocation_kind,
            allocation_table_preexisting,
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn migrate_attempt_identity_disposition(
    tx: &rusqlite::Transaction<'_>,
) -> Result<(), SchemaMigrationError> {
    let mut statement = tx.prepare("PRAGMA table_info(attempt_identities)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<std::collections::HashSet<_>, _>>()?;
    drop(statement);

    if columns.contains("summary_attached") {
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_attempt_identities_task;
             ALTER TABLE attempt_identities RENAME TO attempt_identities_legacy_disposition;
             CREATE TABLE attempt_identities (
                 attempt_id TEXT PRIMARY KEY,
                 execution_id TEXT NOT NULL,
                 ordinal INTEGER NOT NULL,
                 task_id TEXT,
                 owner_surface TEXT NOT NULL,
                 history_disposition INTEGER NOT NULL DEFAULT 0
                     CHECK(history_disposition IN (0, 1, 2)),
                 history_unavailable_reason TEXT,
                 CHECK((history_disposition=2 AND history_unavailable_reason IS NOT NULL
                        AND length(history_unavailable_reason) BETWEEN 1 AND 64)
                    OR (history_disposition IN (0, 1)
                        AND history_unavailable_reason IS NULL)),
                 UNIQUE(execution_id, ordinal)
             );
             INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface,
                 history_disposition, history_unavailable_reason)
             SELECT attempt_id, execution_id, ordinal, task_id, owner_surface,
                    summary_attached, NULL
             FROM attempt_identities_legacy_disposition;
             DROP TABLE attempt_identities_legacy_disposition;
             CREATE INDEX idx_attempt_identities_task
                 ON attempt_identities(task_id, ordinal);",
        )?;
    } else if !columns.contains("history_disposition") {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::ConflictingAuthority,
        ));
    } else if !columns.contains("history_unavailable_reason") {
        tx.execute_batch(
            "ALTER TABLE attempt_identities
                 ADD COLUMN history_unavailable_reason TEXT;",
        )?;
    }
    Ok(())
}

fn migrate_attempt_identity_authority(
    tx: &rusqlite::Transaction<'_>,
) -> Result<(), SchemaMigrationError> {
    let legacy_exists: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name='task_attempt_identities'",
        [],
        |row| row.get(0),
    )?;
    if legacy_exists != 0 {
        tx.execute_batch(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             SELECT legacy.attempt_id, legacy.execution_id, legacy.ordinal, legacy.task_id,
                    'served_task',
                    CASE WHEN EXISTS(
                        SELECT 1 FROM workflow_attempt_summaries summary
                        WHERE summary.attempt_id=legacy.attempt_id
                          AND summary.execution_id=legacy.execution_id
                          AND summary.ordinal=legacy.ordinal
                          AND summary.task_id=legacy.task_id
                          AND summary.surface='served_task'
                    ) THEN 1 ELSE 0 END
             FROM task_attempt_identities legacy
             WHERE 1
             ON CONFLICT(attempt_id) DO NOTHING;",
        )?;
        let invalid: i64 = tx.query_row(
            "SELECT COUNT(*) FROM task_attempt_identities legacy
             LEFT JOIN attempt_identities admitted
               ON admitted.attempt_id=legacy.attempt_id
             WHERE admitted.attempt_id IS NULL
                OR admitted.execution_id<>legacy.execution_id
                OR admitted.ordinal<>legacy.ordinal
                OR admitted.task_id<>legacy.task_id
                OR admitted.owner_surface<>'served_task'",
            [],
            |row| row.get(0),
        )?;
        if invalid != 0 {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::ConflictingAuthority,
            ));
        }
    }

    let locators = {
        let mut statement =
            tx.prepare("SELECT task_id, locator_json FROM task_attempt_locators ORDER BY task_id")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (task_id, json) in locators {
        let locator: bridge_core::task_store::TaskAttemptLocator = serde_json::from_str(&json)
            .map_err(|_| {
                SchemaMigrationError::Validation(MigrationValidationError::MalformedLocator)
            })?;
        if locator.identity.execution_id.as_str() != task_id {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::MalformedLocator,
            ));
        }
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(
                 ?1, ?2, ?3, ?4, 'served_task',
                 CASE WHEN EXISTS(
                     SELECT 1 FROM workflow_attempt_summaries
                     WHERE attempt_id=?1 AND execution_id=?2 AND ordinal=?3
                       AND task_id=?4 AND surface='served_task'
                 ) THEN 1 ELSE 0 END)
             ON CONFLICT(attempt_id) DO NOTHING",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                task_id
            ],
        )?;
        if let Some(reason) = locator.telemetry_unavailable {
            tx.execute(
                "UPDATE attempt_identities
                 SET history_disposition=2, history_unavailable_reason=?2
                 WHERE attempt_id=?1 AND history_disposition=0",
                rusqlite::params![locator.identity.attempt_id.as_str(), reason.as_str()],
            )?;
        }
        let admitted: Option<(String, i64, Option<String>, String)> = tx
            .query_row(
                "SELECT execution_id, ordinal, task_id, owner_surface
                 FROM attempt_identities WHERE attempt_id=?1",
                rusqlite::params![locator.identity.attempt_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if admitted
            != Some((
                locator.identity.execution_id.as_str().to_owned(),
                i64::from(locator.identity.ordinal),
                Some(task_id),
                "served_task".to_owned(),
            ))
        {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::ConflictingAuthority,
            ));
        }
    }

    let summaries = {
        let mut statement = tx.prepare(
            "SELECT attempt_id, execution_id, ordinal, task_id, surface
             FROM workflow_attempt_summaries ORDER BY attempt_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (attempt_id, execution_id, ordinal, task_id, surface) in summaries {
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, ?5, 1)
             ON CONFLICT(attempt_id) DO NOTHING",
            rusqlite::params![attempt_id, execution_id, ordinal, task_id, surface],
        )?;
        let admitted: Option<(String, i64, Option<String>, String)> = tx
            .query_row(
                "SELECT execution_id, ordinal, task_id, owner_surface
                 FROM attempt_identities WHERE attempt_id=?1",
                rusqlite::params![attempt_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if admitted.as_ref().map(|(execution, ord, task, owner)| {
            (execution.as_str(), *ord, task.as_deref(), owner.as_str())
        }) != Some((
            execution_id.as_str(),
            ordinal,
            task_id.as_deref(),
            surface.as_str(),
        )) {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::ConflictingAuthority,
            ));
        }
        let changed = tx.execute(
            "UPDATE attempt_identities SET history_disposition=1 WHERE attempt_id=?1",
            rusqlite::params![attempt_id],
        )?;
        if changed != 1 {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::ConflictingAuthority,
            ));
        }
    }
    if legacy_exists != 0 {
        tx.execute_batch("DROP TABLE task_attempt_identities;")?;
    }
    Ok(())
}

fn migrate_history_allocation(
    tx: &rusqlite::Transaction<'_>,
    requested_kind: Option<HistoryAllocationKind>,
) -> Result<(), SchemaMigrationError> {
    use bridge_core::workflow_history::{
        HISTORY_ATTACHMENT_CHARGE, MAX_CHARGED_BYTES, MAX_TERMINAL_ROWS, RETAINED_SUMMARY_CHARGE,
    };

    let Some(requested_kind) = requested_kind else {
        return Ok(());
    };
    if history_allocation_table_exists(tx)?
        && validate_history_allocation_schema(tx)? == HistoryAccountingSchema::V2
    {
        validate_tagged_history_allocation_v2(
            tx,
            requested_kind,
            requested_kind == HistoryAllocationKind::Platform,
        )?;
        return Ok(());
    }
    let slot_charge = RETAINED_SUMMARY_CHARGE + HISTORY_ATTACHMENT_CHARGE;
    let persisted: Option<HistoryAllocationRow> = tx
        .query_row(
            "SELECT allocation_kind, allocation_state, accounting_version,
                    byte_limit, slot_limit, summary_charge, attachment_charge,
                    charged_bytes, slots_used, terminal_rows
             FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            },
        )
        .optional()?;

    let counts = || -> Result<(i64, i64, i64, i64, i64, i64), rusqlite::Error> {
        let summaries = tx.query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries",
            [],
            |row| row.get(0),
        )?;
        let attachments = tx.query_row(
            "SELECT COUNT(*) FROM workflow_history_attachment",
            [],
            |row| row.get(0),
        )?;
        let terminals = tx.query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='terminal'",
            [],
            |row| row.get(0),
        )?;
        let bad_summaries = tx.query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE charged_bytes<>16384",
            [],
            |row| row.get(0),
        )?;
        let bad_attachments = tx.query_row(
            "SELECT COUNT(*) FROM workflow_history_attachment WHERE charged_bytes<>1024",
            [],
            |row| row.get(0),
        )?;
        let bad_identities = tx.query_row(
            "SELECT COUNT(*)
             FROM workflow_attempt_summaries summary
             LEFT JOIN attempt_identities identity ON identity.attempt_id=summary.attempt_id
             WHERE identity.attempt_id IS NULL OR identity.history_disposition<>1",
            [],
            |row| row.get(0),
        )?;
        Ok((
            summaries,
            attachments,
            terminals,
            bad_summaries,
            bad_attachments,
            bad_identities,
        ))
    };

    if let Some((
        kind,
        state,
        version,
        byte_limit,
        slot_limit,
        summary_charge,
        attachment_charge,
        charged_bytes,
        slots_used,
        terminal_rows,
    )) = persisted
    {
        let resuming_platform = requested_kind == HistoryAllocationKind::Platform
            && HistoryAllocationKind::parse(&kind) == Some(HistoryAllocationKind::Platform)
            && state == "migrating";
        if HistoryAllocationKind::parse(&kind) != Some(requested_kind)
            || (state != "ready" && !resuming_platform)
            || version != 1
            || byte_limit != i64::try_from(MAX_CHARGED_BYTES).unwrap_or(i64::MAX)
            || slot_limit != i64::try_from(MAX_TERMINAL_ROWS).unwrap_or(i64::MAX)
            || summary_charge != i64::try_from(RETAINED_SUMMARY_CHARGE).unwrap_or(i64::MAX)
            || attachment_charge != i64::try_from(HISTORY_ATTACHMENT_CHARGE).unwrap_or(i64::MAX)
        {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::AllocationKind,
            ));
        }
        if requested_kind == HistoryAllocationKind::Platform {
            tx.execute(
                "UPDATE workflow_attempt_summaries SET charged_bytes=16384
                 WHERE charged_bytes<>16384",
                [],
            )?;
        }
        if requested_kind == HistoryAllocationKind::Configured {
            let (summaries, attachments, terminals, bad_summaries, bad_attachments, bad_identities) =
                counts()?;
            let expected_charge =
                summaries.checked_mul(i64::try_from(slot_charge).unwrap_or(i64::MAX));
            if summaries < 0
                || attachments != summaries
                || terminals < 0
                || terminals > summaries
                || slots_used != summaries
                || terminal_rows != terminals
                || expected_charge != Some(charged_bytes)
                || bad_summaries != 0
                || bad_attachments != 0
                || bad_identities != 0
            {
                return Err(SchemaMigrationError::Validation(
                    MigrationValidationError::Corruption,
                ));
            }
        } else if charged_bytes != 0 || slots_used != 0 || terminal_rows != 0 {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
        return Ok(());
    }

    tx.execute(
        "UPDATE attempt_identities SET history_disposition=1,
             history_unavailable_reason=NULL
         WHERE history_disposition=0 AND EXISTS(
             SELECT 1 FROM workflow_attempt_summaries summary
             WHERE summary.attempt_id=attempt_identities.attempt_id)",
        [],
    )?;
    let invalid_identity: i64 = tx.query_row(
        "SELECT COUNT(*) FROM workflow_attempt_summaries summary
         LEFT JOIN attempt_identities identity ON identity.attempt_id=summary.attempt_id
         WHERE identity.attempt_id IS NULL OR identity.history_disposition<>1",
        [],
        |row| row.get(0),
    )?;
    if invalid_identity != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    tx.execute("DELETE FROM workflow_history_attachment", [])?;
    tx.execute(
        "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
         SELECT attempt_id, 1024 FROM workflow_attempt_summaries",
        [],
    )?;
    tx.execute(
        "UPDATE workflow_attempt_summaries SET charged_bytes=16384",
        [],
    )?;

    if requested_kind == HistoryAllocationKind::Configured {
        let maximum_slots = MAX_TERMINAL_ROWS.min(MAX_CHARGED_BYTES / slot_charge);
        loop {
            let summaries: i64 = tx.query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries",
                [],
                |row| row.get(0),
            )?;
            if u64::try_from(summaries).unwrap_or(u64::MAX) <= maximum_slots {
                break;
            }
            let victim: Option<String> = tx
                .query_row(
                    "SELECT attempt_id FROM workflow_attempt_summaries
                     WHERE status='terminal' AND pinned=0 AND cleanup_pending=0
                     ORDER BY completed_ms, attempt_id LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(victim) = victim else {
                return Err(SchemaMigrationError::Validation(
                    MigrationValidationError::CapacityProtected,
                ));
            };
            if tx.execute(
                "DELETE FROM workflow_attempt_summaries
                 WHERE attempt_id=?1 AND status='terminal' AND pinned=0
                   AND cleanup_pending=0",
                rusqlite::params![victim],
            )? != 1
            {
                return Err(SchemaMigrationError::Validation(
                    MigrationValidationError::Corruption,
                ));
            }
        }
        let (summaries, attachments, terminals, bad_summaries, bad_attachments, bad_identities) =
            counts()?;
        if summaries != attachments
            || bad_summaries != 0
            || bad_attachments != 0
            || bad_identities != 0
        {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
        let charged_bytes = summaries
            .checked_mul(i64::try_from(slot_charge).unwrap_or(i64::MAX))
            .ok_or(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ))?;
        tx.execute(
            "INSERT INTO workflow_history_allocation(
                 singleton, allocation_kind, allocation_state, accounting_version,
                 byte_limit, slot_limit, summary_charge, attachment_charge,
                 charged_bytes, slots_used, terminal_rows)
             VALUES(1, 'configured', 'ready', 1, 134217728, 100000,
                    16384, 1024, ?1, ?2, ?3)",
            rusqlite::params![charged_bytes, summaries, terminals],
        )?;
    } else {
        tx.execute(
            "INSERT INTO workflow_history_allocation(
                 singleton, allocation_kind, allocation_state, accounting_version,
                 byte_limit, slot_limit, summary_charge, attachment_charge,
                 charged_bytes, slots_used, terminal_rows)
             VALUES(1, 'platform', 'migrating', 1, 134217728, 100000,
                    16384, 1024, 0, 0, 0)",
            [],
        )?;
    }
    Ok(())
}

fn migrate_workflow_history_columns(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(workflow_attempt_summaries)")?;
    let mut columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<std::collections::HashSet<_>, _>>()?;
    drop(stmt);
    let cleanup_pending_added = !columns.contains("cleanup_pending");
    let allocation_tag_absent: bool = conn.query_row(
        "SELECT NOT EXISTS(
             SELECT 1 FROM workflow_history_allocation WHERE singleton=1
         )",
        [],
        |row| row.get(0),
    )?;
    for (name, declaration) in [
        (
            "workload_fingerprint_complete",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "prompt_acceptance",
            "TEXT NOT NULL DEFAULT 'not_dispatched'",
        ),
        ("producer_terminal", "TEXT NOT NULL DEFAULT 'unknown'"),
        ("final_message", "TEXT NOT NULL DEFAULT 'unknown'"),
        ("process_liveness", "TEXT NOT NULL DEFAULT 'unknown'"),
        (
            "terminal_evidence_capability",
            "TEXT NOT NULL DEFAULT 'unsupported'",
        ),
        ("terminal_evidence_version", "TEXT NOT NULL DEFAULT 'none'"),
        ("terminal_evidence_source", "TEXT NOT NULL DEFAULT 'none'"),
        ("terminal_evidence_complete", "INTEGER NOT NULL DEFAULT 0"),
        ("telemetry_complete", "INTEGER NOT NULL DEFAULT 0"),
        (
            "cleanup_pending",
            "INTEGER NOT NULL DEFAULT 0 CHECK(cleanup_pending IN (0,1))",
        ),
        ("terminal_reserve", "BLOB"),
        (
            "evidence_schema_version",
            "INTEGER NOT NULL DEFAULT 0 CHECK(evidence_schema_version IN (0,1,3))",
        ),
        ("structured_reservation_json", "TEXT"),
        ("controls_json", "TEXT"),
        ("controls_fingerprint", "TEXT"),
        ("expected_node_count", "INTEGER"),
        ("policy_trigger_json", "TEXT"),
    ] {
        if columns.insert(name.to_owned()) {
            conn.execute(
                &format!("ALTER TABLE workflow_attempt_summaries ADD COLUMN {name} {declaration}"),
                [],
            )?;
        }
    }
    widen_workflow_attempt_summaries_evidence_schema_check(conn)?;
    if cleanup_pending_added || allocation_tag_absent {
        // Legacy terminal rows are protected first. Only a valid exact
        // terminal proving that cleanup is already settled may become
        // retention-eligible during this same migration transaction.
        conn.execute(
            "UPDATE workflow_attempt_summaries SET cleanup_pending=1
             WHERE status='terminal'",
            [],
        )?;
        let legacy_terminals = {
            let mut statement = conn.prepare(
                "SELECT attempt_id, terminal_json FROM workflow_attempt_summaries
                 WHERE status='terminal'",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (attempt_id, terminal_json) in legacy_terminals {
            let settled = terminal_json
                .as_deref()
                .and_then(|value| {
                    serde_json::from_str::<bridge_core::workflow_history::AttemptTerminal>(value)
                        .ok()
                })
                .is_some_and(|terminal| {
                    terminal.validate().is_ok() && terminal.cleanup_disposition != "pending"
                });
            if settled {
                conn.execute(
                    "UPDATE workflow_attempt_summaries SET cleanup_pending=0
                     WHERE attempt_id=?1 AND status='terminal' AND cleanup_pending=1",
                    rusqlite::params![attempt_id],
                )?;
            }
        }
    }
    let mut attachment_stmt = conn.prepare("PRAGMA table_info(workflow_history_attachment)")?;
    let attachment_columns = attachment_stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<std::collections::HashSet<_>, _>>()?;
    drop(attachment_stmt);
    if !attachment_columns.contains("activity_json") {
        conn.execute_batch(
            "ALTER TABLE workflow_history_attachment ADD COLUMN activity_json TEXT;",
        )?;
    }
    if !attachment_columns.contains("activity_overflow") {
        conn.execute_batch(
            "ALTER TABLE workflow_history_attachment ADD COLUMN activity_overflow INTEGER
             NOT NULL DEFAULT 0 CHECK(activity_overflow IN (0,1));",
        )?;
    }

    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_workflow_attempt_execution_ordinal
             ON workflow_attempt_summaries(execution_id, ordinal);
         CREATE UNIQUE INDEX IF NOT EXISTS idx_workflow_attempt_parent
             ON workflow_attempt_summaries(parent_attempt_id)
             WHERE parent_attempt_id IS NOT NULL;",
    )?;
    Ok(())
}

fn widen_workflow_attempt_summaries_evidence_schema_check(
    conn: &rusqlite::Connection,
) -> rusqlite::Result<()> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_schema
             WHERE type='table' AND name='workflow_attempt_summaries'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(sql) = sql else {
        return Ok(());
    };
    let old_check = "CHECK(evidence_schema_version IN (0,1))";
    if !sql.contains(old_check) {
        return Ok(());
    }
    let updated = sql.replace(old_check, "CHECK(evidence_schema_version IN (0,1,3))");
    let schema_version: i64 = conn.query_row("PRAGMA schema_version", [], |row| row.get(0))?;
    conn.execute_batch("PRAGMA writable_schema=ON;")?;
    let update_result = conn.execute(
        "UPDATE sqlite_schema SET sql=?1
         WHERE type='table' AND name='workflow_attempt_summaries'",
        rusqlite::params![updated],
    );
    let disable_result = conn.execute_batch("PRAGMA writable_schema=OFF;");
    update_result?;
    disable_result?;
    let next_schema_version = schema_version.saturating_add(1);
    conn.execute_batch(&format!("PRAGMA schema_version={next_schema_version};"))?;
    Ok(())
}

/// Idempotently add additive task/batch schema.
/// Reads existing columns via `PRAGMA table_info`, then issues `ALTER TABLE ADD COLUMN`
/// only for columns that are missing. Safe to call on both fresh and old databases.
fn migrate_tasks_columns(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS batch (
            id TEXT PRIMARY KEY,
            workflow TEXT NOT NULL,
            concurrency INTEGER NOT NULL,
            total INTEGER NOT NULL,
            status TEXT NOT NULL,
            items_json TEXT NOT NULL,
            error TEXT,
            created_ms INTEGER NOT NULL,
            updated_ms INTEGER NOT NULL
        );",
    )?;

    // Collect existing column names for `tasks`.
    let mut stmt = conn.prepare("PRAGMA table_info(tasks)")?;
    let existing: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;

    let additive = [
        ("input", "TEXT NOT NULL DEFAULT ''"),
        ("workflow_spec_json", "TEXT"),
        ("resume_attempts", "INTEGER NOT NULL DEFAULT 0"),
        ("last_resume_ms", "INTEGER"),
        ("session_cwd", "TEXT"),
        ("last_event_seq", "INTEGER NOT NULL DEFAULT 0"),
        ("terminal_seq", "INTEGER"),
        ("journal_complete_from_birth", "INTEGER NOT NULL DEFAULT 0"),
        ("batch_id", "TEXT"),
        ("item_id", "TEXT"),
        ("last_artifact_ms", "INTEGER"),
        ("artifacts_purged_at", "INTEGER"),
        (
            "workflow_outcome",
            "TEXT CHECK(workflow_outcome IN ('completed','completed_degraded','failed','canceled','interrupted'))",
        ),
        ("policy_trigger_json", "TEXT"),
        (
            "terminal_projection_ready",
            "INTEGER NOT NULL DEFAULT 1 CHECK(terminal_projection_ready IN (0, 1))",
        ),
        ("terminal_projection_attempt_id", "TEXT"),
        ("terminal_projection_json", "TEXT"),
    ];
    for (col, def) in additive {
        if !existing.contains(col) {
            conn.execute_batch(&format!("ALTER TABLE tasks ADD COLUMN {col} {def};"))?;
        }
    }
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_tasks_batch_item
            ON tasks(batch_id, item_id) WHERE batch_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_tasks_terminal_projection
            ON tasks(terminal_projection_ready, id);",
    )?;

    // Collect existing column names for `task_node_checkpoints`.
    let mut stmt2 = conn.prepare("PRAGMA table_info(task_node_checkpoints)")?;
    let cp_existing: HashSet<String> = stmt2
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !cp_existing.contains("seq") {
        conn.execute_batch("ALTER TABLE task_node_checkpoints ADD COLUMN seq INTEGER;")?;
    }
    if !cp_existing.contains("usage_json") {
        conn.execute_batch("ALTER TABLE task_node_checkpoints ADD COLUMN usage_json TEXT;")?;
    }
    if !cp_existing.contains("terminal_json") {
        conn.execute_batch("ALTER TABLE task_node_checkpoints ADD COLUMN terminal_json TEXT;")?;
    }
    if !cp_existing.contains("policy_trigger_json") {
        conn.execute_batch(
            "ALTER TABLE task_node_checkpoints ADD COLUMN policy_trigger_json TEXT;",
        )?;
    }

    let mut stmt_v3 = conn.prepare("PRAGMA table_info(task_node_terminals_v3)")?;
    let v3_shape: Vec<(String, i64)> = stmt_v3
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let expected_v3_shape = vec![
        ("task_id".to_owned(), 1),
        ("attempt_id".to_owned(), 2),
        ("node_id".to_owned(), 3),
        ("resource_flight_id".to_owned(), 0),
        ("primary_json".to_owned(), 0),
        ("cleanup_json".to_owned(), 0),
        ("primary_seq".to_owned(), 0),
        ("cleanup_seq".to_owned(), 0),
    ];
    if v3_shape != expected_v3_shape {
        // The old task/node key cannot be migrated by reinterpretation: its
        // rows have no attempt or independent sequence authority.
        return Err(rusqlite::Error::InvalidQuery);
    }

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS task_v3_atomic_admissions (task_id TEXT NOT NULL, attempt_id TEXT NOT NULL, workflow_snapshot_json TEXT NOT NULL, roster_json TEXT NOT NULL, PRIMARY KEY (task_id, attempt_id), FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE, FOREIGN KEY (attempt_id) REFERENCES attempt_identities(attempt_id) ON DELETE CASCADE);",
    )?;

    let mut stmt3 = conn.prepare("PRAGMA table_info(turn_log)")?;
    let turn_existing: HashSet<String> = stmt3
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !turn_existing.contains("usage_finalized_ms") {
        conn.execute_batch("ALTER TABLE turn_log ADD COLUMN usage_finalized_ms INTEGER;")?;
    }
    if !turn_existing.contains("usage_finalization_kind") {
        conn.execute_batch(
            "ALTER TABLE turn_log ADD COLUMN usage_finalization_kind TEXT NOT NULL DEFAULT 'pending';",
        )?;
    }
    if !turn_existing.contains("total_tokens") {
        conn.execute_batch("ALTER TABLE turn_log ADD COLUMN total_tokens INTEGER;")?;
    }

    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_tasks_artifact_retention
            ON tasks(status, updated_ms, last_artifact_ms);
         CREATE INDEX IF NOT EXISTS idx_turn_log_retention
            ON turn_log(usage_finalized_ms, completed_ms);",
    )?;

    Ok(())
}

fn traceparent_to_string(tp: &Option<bridge_core::ports::TraceParent>) -> Option<String> {
    tp.as_ref().map(|t| t.to_header_value())
}

fn traceparent_from_string(raw: Option<String>) -> Option<bridge_core::ports::TraceParent> {
    raw.as_deref()
        .and_then(bridge_core::ports::TraceParent::parse_header_value)
}

fn row_to_turn_log_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<bridge_core::task_store::TurnLogRow> {
    Ok(bridge_core::task_store::TurnLogRow {
        turn_id: bridge_core::ids::TurnId::parse(row.get::<_, String>(0)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        session_id: bridge_core::ids::ContextId::parse(row.get::<_, String>(1)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        task_id: row
            .get::<_, Option<String>>(2)?
            .map(bridge_core::ids::TaskId::parse)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        workflow: row.get(3)?,
        node: row.get(4)?,
        attempt: row.get::<_, i64>(5)? as u32,
        agent: row.get(6)?,
        model: row.get(7)?,
        effort: row.get(8)?,
        mode: row.get(9)?,
        prompt_id: row.get(10)?,
        started_ms: row.get(11)?,
        completed_ms: row.get(12)?,
        latency_ms: row.get::<_, Option<i64>>(13)?.map(|v| v as u64),
        ttft_ms: row.get::<_, Option<i64>>(14)?.map(|v| v as u64),
        outcome: row.get(15)?,
        failure_class: row.get(16)?,
        input_tokens: row.get::<_, Option<i64>>(17)?.map(|v| v as u64),
        output_tokens: row.get::<_, Option<i64>>(18)?.map(|v| v as u64),
        thought_tokens: row.get::<_, Option<i64>>(19)?.map(|v| v as u64),
        cached_read_tokens: row.get::<_, Option<i64>>(20)?.map(|v| v as u64),
        cached_write_tokens: row.get::<_, Option<i64>>(21)?.map(|v| v as u64),
        cost_amount: row.get(22)?,
        cost_currency: row.get(23)?,
        traceparent: traceparent_from_string(row.get(24)?),
        usage_finalized_ms: row.get(25)?,
        usage_finalization_kind: row.get(26)?,
        total_tokens: row.get::<_, Option<i64>>(27)?.map(|v| v as u64),
    })
}

const TURN_LOG_SELECT: &str =
    "SELECT turn_id, session_id, task_id, workflow, node, attempt, agent, model, effort, mode,
        prompt_id, started_ms, completed_ms, latency_ms, ttft_ms, outcome, failure_class,
        input_tokens, output_tokens, thought_tokens, cached_read_tokens, cached_write_tokens,
        cost_amount, cost_currency, traceparent, usage_finalized_ms, usage_finalization_kind,
        total_tokens
 FROM turn_log";

fn insert_journal_event(
    tx: &rusqlite::Transaction<'_>,
    task: &TaskId,
    event: &bridge_core::orch::OrchEvent,
) -> Result<(), BridgeError> {
    let event_json = serde_json::to_string(event).map_err(|_| BridgeError::StoreFailure)?;
    tx.execute(
        "INSERT INTO task_journal(task_id, seq, event_json) VALUES(?1, ?2, ?3)",
        rusqlite::params![task.as_str(), event.seq, event_json],
    )
    .map_err(|_| BridgeError::StoreFailure)?;
    Ok(())
}

fn bump_last_artifact_sql(
    tx: &rusqlite::Transaction<'_>,
    task: &TaskId,
    artifact_ms: i64,
) -> Result<usize, BridgeError> {
    tx.execute(
        "UPDATE tasks
         SET last_artifact_ms = CASE
             WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
             ELSE last_artifact_ms
         END
         WHERE id=?1",
        rusqlite::params![task.as_str(), artifact_ms],
    )
    .map_err(|_| BridgeError::StoreFailure)
}

fn immediate_transaction(
    conn: &rusqlite::Connection,
) -> Result<rusqlite::Transaction<'_>, BridgeError> {
    rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| BridgeError::StoreFailure)
}

fn batch_status_as_str(status: bridge_core::task_store::BatchStatus) -> &'static str {
    use bridge_core::task_store::BatchStatus;
    match status {
        BatchStatus::Working => "working",
        BatchStatus::Completed => "completed",
        BatchStatus::Canceling => "canceling",
        BatchStatus::Canceled => "canceled",
        BatchStatus::Failed => "failed",
    }
}

fn parse_batch_status(s: &str) -> Option<bridge_core::task_store::BatchStatus> {
    use bridge_core::task_store::BatchStatus;
    match s {
        "working" => Some(BatchStatus::Working),
        "completed" => Some(BatchStatus::Completed),
        "canceling" => Some(BatchStatus::Canceling),
        "canceled" => Some(BatchStatus::Canceled),
        "failed" => Some(BatchStatus::Failed),
        _ => None,
    }
}

fn harvest_mode_as_str(mode: bridge_core::attestation::HarvestSanitizationMode) -> &'static str {
    match mode {
        bridge_core::attestation::HarvestSanitizationMode::Off => "off",
        bridge_core::attestation::HarvestSanitizationMode::AttestedPrefixV1 => "attested_prefix_v1",
    }
}

fn parse_harvest_mode(
    raw: &str,
) -> rusqlite::Result<bridge_core::attestation::HarvestSanitizationMode> {
    match raw {
        "off" => Ok(bridge_core::attestation::HarvestSanitizationMode::Off),
        "attested_prefix_v1" => {
            Ok(bridge_core::attestation::HarvestSanitizationMode::AttestedPrefixV1)
        }
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn harvest_decision_as_str(decision: HarvestDecision) -> &'static str {
    match decision {
        HarvestDecision::KeptOff => "kept_off",
        HarvestDecision::KeptNoAttestation => "kept_no_attestation",
        HarvestDecision::KeptInvalidAttestation => "kept_invalid_attestation",
        HarvestDecision::KeptSuspiciousAttestation => "kept_suspicious_attestation",
        HarvestDecision::KeptZeroPrefix => "kept_zero_prefix",
        HarvestDecision::CutAttested => "cut_attested",
    }
}

fn parse_harvest_decision(raw: &str) -> rusqlite::Result<HarvestDecision> {
    match raw {
        "kept_off" => Ok(HarvestDecision::KeptOff),
        "kept_no_attestation" => Ok(HarvestDecision::KeptNoAttestation),
        "kept_invalid_attestation" => Ok(HarvestDecision::KeptInvalidAttestation),
        "kept_suspicious_attestation" => Ok(HarvestDecision::KeptSuspiciousAttestation),
        "kept_zero_prefix" => Ok(HarvestDecision::KeptZeroPrefix),
        "cut_attested" => Ok(HarvestDecision::CutAttested),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn u64_to_i64_harvest(value: u64, field: &str) -> Result<i64, HarvestAuditStoreError> {
    i64::try_from(value).map_err(|_| {
        HarvestAuditStoreError::Encoding(format!("{field} exceeds SQLite INTEGER range"))
    })
}

fn nonnegative_i64_to_u64(value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn nonnegative_i64_to_u32(value: i64) -> rusqlite::Result<u32> {
    u32::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn blob32(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<[u8; 32]> {
    let bytes: Vec<u8> = row.get(idx)?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(arr)
}

fn json_from_sql<T: serde::de::DeserializeOwned>(raw: String) -> rusqlite::Result<T> {
    serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)
}

const HARVEST_BUNDLE_SELECT: &str = "SELECT
    r.audit_id, r.task_id, r.run_id, r.node_id, r.attempt_id, r.turn_id,
    r.backend_id, r.producer_id, r.declared_capability_json, r.raw_body,
    r.raw_len_bytes, r.raw_body_sha256, r.prefix_attestation_json,
    r.provenance_sha256, r.created_at_ms,
    d.mode, d.decision, d.reason, d.node_id, d.producer_id, d.issuer_id,
    d.raw_body_sha256, d.effective_body_sha256, d.raw_len_bytes,
    d.effective_len_bytes, d.cut_byte_offset, d.provenance_sha256,
    d.suspicious_threshold_percent, d.created_at_ms
 FROM harvest_raw_records_v1 r
 JOIN harvest_sanitization_decisions_v1 d ON d.audit_id = r.audit_id";

fn row_to_harvest_bundle(row: &rusqlite::Row<'_>) -> rusqlite::Result<HarvestAuditBundleV1> {
    let declared_capability_json: String = row.get(8)?;
    let prefix_attestation_json: String = row.get(12)?;
    let raw = HarvestRawRecordV1 {
        schema_version: bridge_core::harvest::HARVEST_SCHEMA_VERSION,
        audit_id: row.get(0)?,
        task_id: row.get(1)?,
        run_id: row.get(2)?,
        node_id: row.get(3)?,
        attempt_id: nonnegative_i64_to_u32(row.get(4)?)?,
        turn_id: row.get(5)?,
        backend_id: row.get(6)?,
        producer_id: row.get(7)?,
        declared_capability: json_from_sql(declared_capability_json)?,
        raw_body: row.get(9)?,
        raw_len_bytes: nonnegative_i64_to_u64(row.get(10)?)?,
        raw_body_sha256: blob32(row, 11)?,
        prefix_attestation: json_from_sql(prefix_attestation_json)?,
        provenance_sha256: blob32(row, 13)?,
    };
    let cut_i64: Option<i64> = row.get(25)?;
    let decision = HarvestSanitizationDecisionV1 {
        schema_version: bridge_core::harvest::HARVEST_SCHEMA_VERSION,
        audit_id: raw.audit_id.clone(),
        mode: parse_harvest_mode(&row.get::<_, String>(15)?)?,
        decision: parse_harvest_decision(&row.get::<_, String>(16)?)?,
        reason: row.get(17)?,
        node_id: row.get(18)?,
        producer_id: row.get(19)?,
        issuer_id: row.get(20)?,
        raw_body_sha256: blob32(row, 21)?,
        effective_body_sha256: blob32(row, 22)?,
        raw_len_bytes: nonnegative_i64_to_u64(row.get(23)?)?,
        effective_len_bytes: nonnegative_i64_to_u64(row.get(24)?)?,
        cut_byte_offset: cut_i64.map(nonnegative_i64_to_u64).transpose()?,
        provenance_sha256: blob32(row, 26)?,
        suspicious_threshold_percent: u8::try_from(row.get::<_, i64>(27)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
    };
    Ok(HarvestAuditBundleV1 {
        raw,
        decision,
        created_at_ms: row.get(14)?,
    })
}

fn harvest_attempt_key(raw: &HarvestRawRecordV1) -> (&str, &str, i64, &str) {
    (
        raw.run_id.as_str(),
        raw.node_id.as_str(),
        i64::from(raw.attempt_id),
        raw.turn_id.as_str(),
    )
}

#[async_trait::async_trait]
impl SessionStore for SqliteStore {
    async fn put(&self, task: &TaskId, session: &SessionId) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions(task_id, session_id) VALUES(?1, ?2)
             ON CONFLICT(task_id) DO UPDATE SET session_id = excluded.session_id",
            rusqlite::params![task.as_str(), session.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn session_for(&self, task: &TaskId) -> Result<Option<SessionId>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT session_id FROM sessions WHERE task_id = ?1")
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        match rows.next().map_err(|_| BridgeError::StoreFailure)? {
            None => Ok(None),
            Some(row) => {
                let sid: Option<String> = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                match sid {
                    None => Ok(None),
                    Some(s) => Ok(Some(
                        SessionId::parse(s).map_err(|_| BridgeError::StoreFailure)?,
                    )),
                }
            }
        }
    }

    async fn put_pending(&self, task: &TaskId, req: &PendingRequest) -> Result<(), BridgeError> {
        let kind_str = match req.kind {
            PendingKind::Permission => "permission",
            PendingKind::Auth => "auth",
        };
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions(task_id, pending_request_id, pending_kind)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(task_id) DO UPDATE SET
               pending_request_id = excluded.pending_request_id,
               pending_kind = excluded.pending_kind",
            rusqlite::params![task.as_str(), req.request_id.as_str(), kind_str],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn take_pending(&self, task: &TaskId) -> Result<Option<PendingRequest>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT pending_request_id, pending_kind
                 FROM sessions WHERE task_id = ?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        let row = rows.next().map_err(|_| BridgeError::StoreFailure)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let request_id: Option<String> = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
        let kind_str: Option<String> = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
        match (request_id, kind_str) {
            (Some(rid), Some(k)) => {
                let kind = match k.as_str() {
                    "auth" => PendingKind::Auth,
                    _ => PendingKind::Permission,
                };
                // Clear the pending columns atomically.
                conn.execute(
                    "UPDATE sessions SET pending_request_id = NULL, pending_kind = NULL
                     WHERE task_id = ?1",
                    rusqlite::params![task.as_str()],
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                Ok(Some(PendingRequest {
                    request_id: rid,
                    kind,
                }))
            }
            _ => Ok(None),
        }
    }

    async fn set_peer_task(&self, task: &TaskId, peer: &PeerTaskId) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions(task_id, peer_task_id) VALUES(?1, ?2)
             ON CONFLICT(task_id) DO UPDATE SET peer_task_id = excluded.peer_task_id",
            rusqlite::params![task.as_str(), peer.0.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn peer_task_for(&self, task: &TaskId) -> Result<Option<PeerTaskId>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT peer_task_id FROM sessions WHERE task_id = ?1")
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        match rows.next().map_err(|_| BridgeError::StoreFailure)? {
            None => Ok(None),
            Some(row) => {
                let pid: Option<String> = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                Ok(pid.map(PeerTaskId))
            }
        }
    }

    async fn request_cancel(&self, task: &TaskId) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions(task_id, cancel_requested) VALUES(?1, 1)
             ON CONFLICT(task_id) DO UPDATE SET cancel_requested = 1",
            rusqlite::params![task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn cancel_requested(&self, task: &TaskId) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT cancel_requested FROM sessions WHERE task_id = ?1")
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        match rows.next().map_err(|_| BridgeError::StoreFailure)? {
            None => Ok(false),
            Some(row) => {
                let flag: i64 = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                Ok(flag != 0)
            }
        }
    }

    async fn set_fanout(&self, task: &TaskId) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions(task_id, fanout) VALUES(?1, 1)
             ON CONFLICT(task_id) DO UPDATE SET fanout = 1",
            rusqlite::params![task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn is_fanout(&self, task: &TaskId) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT fanout FROM sessions WHERE task_id = ?1")
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        match rows.next().map_err(|_| BridgeError::StoreFailure)? {
            None => Ok(false),
            Some(row) => {
                let flag: i64 = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                Ok(flag != 0)
            }
        }
    }
}

#[async_trait::async_trait]
impl HarvestAuditStore for SqliteStore {
    async fn commit_bundle(
        &self,
        raw: HarvestRawRecordV1,
        decision: HarvestSanitizationDecisionV1,
    ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
        bridge_core::task_store::validate_harvest_bundle_shape(&raw, &decision)?;
        let raw_len_i64 = u64_to_i64_harvest(raw.raw_len_bytes, "raw_len_bytes")?;
        let effective_len_i64 =
            u64_to_i64_harvest(decision.effective_len_bytes, "effective_len_bytes")?;
        let decision_raw_len_i64 =
            u64_to_i64_harvest(decision.raw_len_bytes, "decision.raw_len_bytes")?;
        let cut_i64 = decision
            .cut_byte_offset
            .map(|v| u64_to_i64_harvest(v, "cut_byte_offset"))
            .transpose()?;
        let declared_capability_json = serde_json::to_string(&raw.declared_capability)
            .map_err(|e| HarvestAuditStoreError::Encoding(e.to_string()))?;
        let prefix_attestation_json = serde_json::to_string(&raw.prefix_attestation)
            .map_err(|e| HarvestAuditStoreError::Encoding(e.to_string()))?;

        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)
            .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
        let existing_by_audit = tx
            .query_row(
                &format!("{HARVEST_BUNDLE_SELECT} WHERE r.audit_id=?1"),
                rusqlite::params![raw.audit_id.as_str()],
                row_to_harvest_bundle,
            )
            .optional()
            .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
        if let Some(existing) = existing_by_audit {
            if existing.raw == raw && existing.decision == decision {
                tx.commit()
                    .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
                return Ok(HarvestAuditCommit::AlreadyPresentIdentical);
            }
            return Err(HarvestAuditStoreError::IntegrityConflict {
                audit_id: raw.audit_id,
            });
        }

        let (run_id, node_id, attempt_id, turn_id) = harvest_attempt_key(&raw);
        let existing_attempt: Option<String> = tx
            .query_row(
                "SELECT audit_id FROM harvest_raw_records_v1
                 WHERE run_id=?1 AND node_id=?2 AND attempt_id=?3 AND turn_id=?4",
                rusqlite::params![run_id, node_id, attempt_id, turn_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
        if existing_attempt.is_some() {
            return Err(HarvestAuditStoreError::IntegrityConflict {
                audit_id: raw.audit_id,
            });
        }

        let created_at_ms = durable_retention_ms((self.now_ms)());
        tx.execute(
            "INSERT INTO harvest_raw_records_v1(
                audit_id, task_id, run_id, node_id, attempt_id, turn_id, backend_id,
                producer_id, declared_capability_json, raw_body, raw_len_bytes,
                raw_body_sha256, prefix_attestation_json, provenance_sha256, created_at_ms
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            rusqlite::params![
                raw.audit_id.as_str(),
                raw.task_id.as_str(),
                raw.run_id.as_str(),
                raw.node_id.as_str(),
                i64::from(raw.attempt_id),
                raw.turn_id.as_str(),
                raw.backend_id.as_str(),
                raw.producer_id.as_str(),
                declared_capability_json,
                raw.raw_body.as_str(),
                raw_len_i64,
                raw.raw_body_sha256.as_slice(),
                prefix_attestation_json,
                raw.provenance_sha256.as_slice(),
                created_at_ms,
            ],
        )
        .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
        tx.execute(
            "INSERT INTO harvest_sanitization_decisions_v1(
                audit_id, mode, decision, reason, node_id, producer_id, issuer_id,
                raw_body_sha256, effective_body_sha256, raw_len_bytes, effective_len_bytes,
                cut_byte_offset, provenance_sha256, suspicious_threshold_percent, created_at_ms
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            rusqlite::params![
                decision.audit_id.as_str(),
                harvest_mode_as_str(decision.mode),
                harvest_decision_as_str(decision.decision),
                decision.reason.as_deref(),
                decision.node_id.as_str(),
                decision.producer_id.as_str(),
                decision.issuer_id.as_deref(),
                decision.raw_body_sha256.as_slice(),
                decision.effective_body_sha256.as_slice(),
                decision_raw_len_i64,
                effective_len_i64,
                cut_i64,
                decision.provenance_sha256.as_slice(),
                i64::from(decision.suspicious_threshold_percent),
                created_at_ms,
            ],
        )
        .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
        tx.commit()
            .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
        Ok(HarvestAuditCommit::Inserted)
    }

    async fn get_by_audit_id(
        &self,
        audit_id: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("{HARVEST_BUNDLE_SELECT} WHERE r.audit_id=?1"),
            rusqlite::params![audit_id],
            row_to_harvest_bundle,
        )
        .optional()
        .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))
    }

    async fn get_by_attempt_key(
        &self,
        run_id: &str,
        node_id: &str,
        attempt_id: u32,
        turn_id: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!(
                "{HARVEST_BUNDLE_SELECT}
                 WHERE r.run_id=?1 AND r.node_id=?2 AND r.attempt_id=?3 AND r.turn_id=?4"
            ),
            rusqlite::params![run_id, node_id, i64::from(attempt_id), turn_id],
            row_to_harvest_bundle,
        )
        .optional()
        .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))
    }

    async fn list_by_task_id(
        &self,
        task_id: &str,
        after_audit_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        let conn = self.conn.lock().unwrap();
        let cursor = match after_audit_id {
            Some(after) => conn
                .query_row(
                    "SELECT created_at_ms, audit_id
                     FROM harvest_raw_records_v1
                     WHERE task_id=?1 AND audit_id=?2",
                    rusqlite::params![task_id, after],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?,
            None => None,
        };
        if after_audit_id.is_some() && cursor.is_none() {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        match cursor {
            Some((created_at_ms, audit_id)) => {
                let mut stmt = conn
                    .prepare(&format!(
                        "{HARVEST_BUNDLE_SELECT}
                         WHERE r.task_id=?1
                           AND (r.created_at_ms > ?2
                                OR (r.created_at_ms = ?2 AND r.audit_id > ?3))
                         ORDER BY r.created_at_ms ASC, r.audit_id ASC
                         LIMIT ?4"
                    ))
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
                let mut rows = stmt
                    .query(rusqlite::params![
                        task_id,
                        created_at_ms,
                        audit_id,
                        i64::from(limit)
                    ])
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?
                {
                    out.push(
                        row_to_harvest_bundle(row)
                            .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?,
                    );
                }
            }
            None => {
                let mut stmt = conn
                    .prepare(&format!(
                        "{HARVEST_BUNDLE_SELECT}
                         WHERE r.task_id=?1
                         ORDER BY r.created_at_ms ASC, r.audit_id ASC
                         LIMIT ?2"
                    ))
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
                let mut rows = stmt
                    .query(rusqlite::params![task_id, i64::from(limit)])
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?
                {
                    out.push(
                        row_to_harvest_bundle(row)
                            .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?,
                    );
                }
            }
        }
        Ok(out)
    }
}

// Shared by ordinary V2 checkpoints and candidate completion. Replay is exact
// checkpoint evidence, independent of later task-level trigger publication.
fn decode_checkpoint_evidence_v2(
    terminal_json: Option<&str>,
    policy_trigger_json: Option<&str>,
) -> Result<(), BridgeError> {
    if let Some(terminal) = terminal_json {
        bridge_core::execution_policy::NodeTerminalV1::decode_canonical(terminal.as_bytes())
            .map_err(|_| BridgeError::StoreFailure)?;
    } else if policy_trigger_json.is_some() {
        return Err(BridgeError::StoreFailure);
    }
    if let Some(trigger) = policy_trigger_json {
        bridge_core::execution_policy::PolicyTriggerV1::decode_canonical(trigger.as_bytes())
            .map_err(|_| BridgeError::StoreFailure)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn prepare_checkpoint_v2(
    conn: &rusqlite::Connection,
    task: &TaskId,
    node: &NodeId,
    output: &str,
    ok: bool,
    usage_json: Option<&str>,
    terminal_json: Option<&str>,
    policy_trigger_json: Option<&str>,
) -> Result<Option<i64>, BridgeError> {
    decode_checkpoint_evidence_v2(terminal_json, policy_trigger_json)?;
    type CheckpointRow = (
        String,
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let existing: Option<CheckpointRow> = conn
        .query_row(
            "SELECT output, ok, seq, usage_json, terminal_json, policy_trigger_json
                 FROM task_node_checkpoints WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)?;
    let stored_trigger: Option<String> = conn
        .query_row(
            "SELECT policy_trigger_json FROM tasks WHERE id=?1",
            rusqlite::params![task.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)?
        .ok_or(BridgeError::StoreFailure)?;
    if let Some((
        stored_output,
        stored_ok,
        stored_seq,
        stored_usage,
        stored_terminal,
        stored_checkpoint_trigger,
    )) = existing
    {
        if stored_output == output
            && stored_ok == i64::from(ok)
            && stored_usage.as_deref() == usage_json
            && stored_terminal.as_deref() == terminal_json
            && stored_checkpoint_trigger.as_deref() == policy_trigger_json
        {
            return Ok(Some(stored_seq));
        }
        return Err(BridgeError::StoreFailure);
    }
    if let Some(trigger) = policy_trigger_json {
        if stored_trigger
            .as_deref()
            .is_some_and(|stored| stored != trigger)
        {
            return Err(BridgeError::StoreFailure);
        }
        conn.execute(
            "UPDATE tasks SET policy_trigger_json=?2 WHERE id=?1",
            rusqlite::params![task.as_str(), trigger],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
    }
    Ok(None)
}

// Recovery and preparation share the usage -> primary lock/transaction order.
// Both databases remain pinned while validating evidence and granting a visit.
fn candidate_owner_v1(
    conn: &rusqlite::Connection,
    task: &TaskId,
    owner: &bridge_core::ids::AttemptIdentity,
) -> Result<(), BridgeError> {
    let admitted = |ordinal| {
        conn.query_row(
        "SELECT attempt_id FROM attempt_identities WHERE execution_id=?1 AND task_id=?2 AND ordinal=?3",
        rusqlite::params![owner.execution_id.as_str(), task.as_str(), ordinal], |r| r.get::<_, String>(0),
    ).map_err(|_| BridgeError::StoreFailure)
    };
    if owner.execution_id.as_str() != task.as_str()
        || admitted(owner.ordinal)? != owner.attempt_id.as_str()
        || if owner.ordinal == 0 {
            owner.parent_attempt_id.is_some()
        } else {
            owner.parent_attempt_id.as_ref().map(|id| id.as_str())
                != Some(admitted(owner.ordinal - 1)?.as_str())
        }
    {
        return Err(BridgeError::InvalidStateTransition);
    }
    Ok(())
}

fn candidate_evidence_v1(
    conn: &rusqlite::Connection,
    usage: &rusqlite::Connection,
    task: &TaskId,
    node: &NodeId,
    progress: &bridge_core::task_store::CandidateProgressV1,
) -> Result<bridge_core::ids::AttemptIdentity, BridgeError> {
    let json: String = conn
        .query_row(
            "SELECT locator_json FROM task_attempt_locators WHERE task_id=?1",
            [task.as_str()],
            |r| r.get(0),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
    let current: bridge_core::task_store::TaskAttemptLocator =
        serde_json::from_str(&json).map_err(|_| BridgeError::StoreFailure)?;
    candidate_owner_v1(conn, task, &current.identity)?;
    let workflow: String = conn
        .query_row(
            "SELECT workflow FROM tasks WHERE id=?1",
            [task.as_str()],
            |r| r.get(0),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
    let mut rows = Vec::new();
    for visit in &progress.visits {
        candidate_owner_v1(conn, task, &visit.owner)?;
        if visit.owner.ordinal > current.identity.ordinal {
            return Err(BridgeError::InvalidStateTransition);
        }
        let json: String = usage
            .query_row(
                "SELECT record_json FROM usage_attempts_v1 WHERE id=?1",
                [&visit.accounting_id],
                |r| r.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let row: UsageAttemptV1 =
            serde_json::from_str(&json).map_err(|_| BridgeError::StoreFailure)?;
        if row.id != visit.accounting_id {
            return Err(BridgeError::InvalidStateTransition);
        }
        rows.push(row);
    }
    progress.validate_accounting(&rows, &workflow, node)?;
    let checkpoint = conn.query_row(
        "SELECT output,ok,usage_json,terminal_json,policy_trigger_json FROM task_node_checkpoints WHERE task_id=?1 AND node_id=?2",
        rusqlite::params![task.as_str(), node.as_str()], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?,
        )),
    ).optional().map_err(|_| BridgeError::StoreFailure)?;
    match (&progress.terminal, checkpoint) {
        (None, None) => {}
        (Some(output), Some((text, ok, usage, terminal, trigger))) => {
            decode_checkpoint_evidence_v2(terminal.as_deref(), trigger.as_deref())?;
            let usage = usage
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|_| BridgeError::StoreFailure)?;
            if text != output.output || ok != i64::from(output.ok) || usage != output.usage {
                return Err(BridgeError::InvalidStateTransition);
            }
        }
        _ => return Err(BridgeError::InvalidStateTransition),
    }
    Ok(current.identity)
}

impl SqliteStore {
    #[allow(clippy::too_many_arguments)]
    fn claim_resume_attempt_with_locator_inner(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
        expected: &bridge_core::task_store::TaskAttemptLocator,
        next: &bridge_core::task_store::TaskAttemptLocator,
        generation: Option<u32>,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        use bridge_core::task_store::ResumeClaim;
        if !expected.belongs_to(task) || !next.is_direct_successor_of(expected) {
            return Err(BridgeError::StoreFailure);
        }
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        let current: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT t.resume_attempts, t.status, l.locator_json
                 FROM tasks t
                 JOIN task_attempt_locators l ON l.task_id=t.id
                 WHERE t.id=?1",
                rusqlite::params![task.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (attempts, status, locator_json) = current.ok_or(BridgeError::StoreFailure)?;
        let current_locator: bridge_core::task_store::TaskAttemptLocator =
            serde_json::from_str(&locator_json).map_err(|_| BridgeError::StoreFailure)?;
        if generation.is_some() && self.recovery.claimed(task) {
            return Err(BridgeError::StoreFailure);
        }
        if status != "working"
            || generation.is_some_and(|n| i64::from(n) != attempts)
            || &current_locator != expected
        {
            return Err(BridgeError::StoreFailure);
        }
        if attempts >= i64::from(cap) {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(ResumeClaim::Exhausted);
        }
        let next_attempt = attempts.checked_add(1).ok_or(BridgeError::StoreFailure)?;
        let next_json = serde_json::to_string(next).map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                next.identity.attempt_id.as_str(),
                next.identity.execution_id.as_str(),
                i64::from(next.identity.ordinal),
                task.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let task_changed = tx
            .execute(
                "UPDATE tasks
                 SET resume_attempts=?2, last_resume_ms=?3, updated_ms=?4
                 WHERE id=?1 AND status='working' AND resume_attempts=?5",
                rusqlite::params![
                    task.as_str(),
                    next_attempt,
                    now_ms,
                    durable_retention_ms(now_ms),
                    attempts
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let locator_changed = tx
            .execute(
                "UPDATE task_attempt_locators SET locator_json=?2
                 WHERE task_id=?1 AND locator_json=?3",
                rusqlite::params![task.as_str(), next_json, locator_json],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if task_changed != 1 || locator_changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        if generation.is_some() {
            self.recovery.mark_claimed(task, &next.identity.attempt_id);
        }
        Ok(ResumeClaim::Resumable {
            attempt: u32::try_from(next_attempt).map_err(|_| BridgeError::StoreFailure)?,
        })
    }
    #[allow(clippy::too_many_arguments)]
    fn set_terminal_sequenced_inner(
        &self,
        task: &TaskId,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        generation: Option<u32>,
    ) -> Result<i64, BridgeError> {
        let workflow_outcome = match status {
            bridge_core::task_store::TaskRecordStatus::Completed => "completed",
            bridge_core::task_store::TaskRecordStatus::Failed => "failed",
            bridge_core::task_store::TaskRecordStatus::Canceled => "canceled",
            bridge_core::task_store::TaskRecordStatus::Interrupted => "interrupted",
            bridge_core::task_store::TaskRecordStatus::Working => {
                return Err(BridgeError::StoreFailure);
            }
        };
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        if generation.is_some() && self.recovery.claimed(task) {
            return Err(BridgeError::StoreFailure);
        }
        // Reject a late recovery refusal in the same transaction that allocates
        // its sequence: a preceding coordinator read cannot fence completion.
        let n = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1 AND terminal_projection_ready=1
                   AND (?3 <> 'interrupted' OR status='working') AND (?4 IS NULL OR (status='working' AND resume_attempts=?4))",
                rusqlite::params![
                    task.as_str(),
                    durable_retention_ms((self.now_ms)()),
                    status.as_str(), generation
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        // Write the terminal status, result, error, and record terminal_seq.
        tx.execute(
            "UPDATE tasks SET status=?2, result=?3, error=?4, updated_ms=?5, terminal_seq=?6,
                workflow_outcome=?7,
                terminal_projection_ready=1, terminal_projection_attempt_id=NULL,
                terminal_projection_json=NULL WHERE id=?1",
            rusqlite::params![
                task.as_str(),
                status.as_str(),
                result,
                error,
                durable_retention_ms(ts),
                seq,
                workflow_outcome,
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        // Clear all start rows for this task.
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1",
            rusqlite::params![task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::Terminal {
                status: bridge_core::task_store::terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_string(),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }
}

#[async_trait::async_trait]
impl bridge_core::task_store::TaskStore for SqliteStore {
    fn recovery_fence(&self) -> Option<&bridge_core::task_store::RecoveryFence> {
        Some(&self.recovery)
    }

    async fn admit_usage_attempt_v1(
        &self,
        policy: Option<&bridge_core::governance::BudgetPolicyV1>,
        attempt: &bridge_core::ids::AttemptId,
        context: &bridge_core::governance::BudgetContextV1,
        candidate: &bridge_core::governance::BudgetCandidateV1,
    ) -> bridge_core::governance::BudgetAdmissionOutcomeV1 {
        use bridge_core::governance::*;
        match self.with_usage_conn(|conn| {
            crate::governance::admit(conn, policy, attempt, context, candidate, &*self.now_ms, &|row, coverage| {
                let primary = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
                // The initial ledger row proves birth during coverage. A still-active initial
                // attempt with no dispatch also proves a fresh lazy-initialization bootstrap;
                // do not backdate global/day coverage or infer birth from missing usage rows.
                primary.query_row("SELECT EXISTS(SELECT 1 FROM workflow_attempt_summaries
                    WHERE execution_id=?1 AND ordinal=0 AND parent_attempt_id IS NULL
                    AND (started_ms>=?2 OR (attempt_id=?3 AND status='active'
                        AND prompt_acceptance='not_dispatched' AND
                        (SELECT count(*) FROM workflow_attempt_summaries WHERE execution_id=?1)=1)))",
                    rusqlite::params![row.attribution.execution, coverage, row.attribution.run_attempt], |r| r.get(0))
                    .map_err(|_| BridgeError::StoreFailure)
            })
        }) {
            Ok(outcome) => outcome,
            Err(BridgeError::BudgetRefused { refusal }) => {
                BudgetAdmissionOutcomeV1::Refused(*refusal)
            }
            Err(_) => BudgetAdmissionOutcomeV1::Refused(BudgetRefusalV1::new(
                BudgetRefusalReasonV1::AccountingUnavailable,
            )),
        }
    }
    async fn start_usage_attempt_v1(&self, row: &UsageAttemptV1) -> Result<(), BridgeError> {
        bridge_core::ids::AttemptId::parse(&row.id)?;
        if row.dispatched
            || row.finalized
            || row.cost_invalid
            || row.usage != Default::default()
            || row.utc_day != row.started_ms.div_euclid(86_400_000)
            || row
                .attribution
                .execution
                .as_deref()
                .and_then(|s| bridge_core::ids::ExecutionId::parse(s).ok())
                .is_none()
            || row
                .attribution
                .run_attempt
                .as_deref()
                .and_then(|s| bridge_core::ids::AttemptId::parse(s).ok())
                .is_none()
        {
            return Err(BridgeError::StoreFailure);
        }
        self.with_usage_conn(|conn| {
            let json = serde_json::to_string(row).map_err(|_| BridgeError::StoreFailure)?;
            conn.execute(
                "INSERT INTO usage_attempts_v1 VALUES(?1, ?2)",
                rusqlite::params![row.id, json],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            Ok(())
        })
    }
    async fn update_usage_attempt_v1(
        &self,
        id: &str,
        dispatched: bool,
        usage: Option<bridge_core::orch::UsageSnapshot>,
        finalized: bool,
    ) -> Result<(), BridgeError> {
        self.update_usage_attempt_with_resolved_model_v1(id, dispatched, usage, finalized, None)
            .await
    }
    async fn update_usage_attempt_with_resolved_model_v1(
        &self,
        id: &str,
        dispatched: bool,
        usage: Option<bridge_core::orch::UsageSnapshot>,
        finalized: bool,
        resolved_raw_model: Option<&str>,
    ) -> Result<(), BridgeError> {
        self.with_usage_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| BridgeError::StoreFailure)?;
            let json: String = tx
                .query_row(
                    "SELECT record_json FROM usage_attempts_v1 WHERE id=?1",
                    [id],
                    |r| r.get(0),
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut row: UsageAttemptV1 =
                serde_json::from_str(&json).map_err(|_| BridgeError::StoreFailure)?;
            let mut overrun = false;
            if !row.finalized {
                row.dispatched |= dispatched;
                if let Some(raw) = resolved_raw_model
                    .and_then(bridge_core::accounting::sanitize_resolved_raw_model)
                {
                    if row.attribution.resolved_raw_model.is_none() {
                        row.attribution.resolved_raw_model = Some(raw.to_owned());
                    }
                }
                if let Some(usage) = usage {
                    row.observe(usage);
                }
                row.finalized = finalized;
                overrun = crate::governance::reconcile(&tx, &row)?;
                let json = serde_json::to_string(&row).map_err(|_| BridgeError::StoreFailure)?;
                tx.execute(
                    "UPDATE usage_attempts_v1 SET record_json=?2 WHERE id=?1",
                    rusqlite::params![id, json],
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            }
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            if overrun {
                if tracing::enabled!(tracing::Level::WARN) {
                    tracing::warn!("governed turn completed above its token allowance");
                } else {
                    eprintln!("governed turn completed above its token allowance");
                }
            }
            Ok(())
        })
    }
    async fn ensure_usage_coverage_v1(&self) -> Result<(), BridgeError> {
        self.with_usage_conn(|_| Ok(()))
    }
    async fn usage_summary_v1(&self, query: &UsageQueryV1) -> Result<UsageSummaryV1, BridgeError> {
        self.with_usage_conn(|conn| {
            let coverage = conn
                .query_row(
                    "SELECT started_ms FROM usage_coverage_v1 WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut stmt = conn
                .prepare("SELECT record_json FROM usage_attempts_v1 ORDER BY id")
                .map_err(|_| BridgeError::StoreFailure)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut attempts = Vec::new();
            for row in rows {
                attempts.push(
                    serde_json::from_str(&row.map_err(|_| BridgeError::StoreFailure)?)
                        .map_err(|_| BridgeError::StoreFailure)?,
                );
            }
            summarize_v1(coverage, attempts, query)
        })
    }

    fn workflow_ledger_admission(&self) -> bridge_core::execution_policy::LedgerAdmissionV1 {
        bridge_core::execution_policy::LedgerAdmissionV1::DurablePrimaryTaskStore
    }

    async fn create(&self, rec: &bridge_core::task_store::TaskRecord) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                               last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                               journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                rec.status.as_str(),
                rec.result,
                rec.error,
                rec.created_ms,
                rec.updated_ms,
                rec.last_artifact_ms,
                rec.input,
                rec.workflow_spec_json,
                rec.resume_attempts as i64,
                rec.session_cwd,
                rec.batch_id.as_ref().map(|b| b.as_str()),
                rec.item_id,
                rec.artifacts_purged_at
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn create_with_attempt_locator(
        &self,
        rec: &bridge_core::task_store::TaskRecord,
        locator: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<(), BridgeError> {
        if !locator.belongs_to(&rec.id) {
            return Err(BridgeError::StoreFailure);
        }
        let json = serde_json::to_string(locator).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        tx.execute(
            "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                               last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                               journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                rec.status.as_str(),
                rec.result,
                rec.error,
                rec.created_ms,
                rec.updated_ms,
                rec.last_artifact_ms,
                rec.input,
                rec.workflow_spec_json,
                i64::from(rec.resume_attempts),
                rec.session_cwd,
                rec.batch_id.as_ref().map(|b| b.as_str()),
                rec.item_id,
                rec.artifacts_purged_at
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                rec.id.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO task_attempt_locators(task_id, locator_json) VALUES(?1, ?2)",
            rusqlite::params![rec.id.as_str(), json],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)
    }

    async fn create_with_attempt_locator_and_v3_reservation(
        &self,
        rec: &bridge_core::task_store::TaskRecord,
        locator: &bridge_core::task_store::TaskAttemptLocator,
        reservation: &bridge_core::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        reservation
            .validate()
            .map_err(|_| BridgeError::StoreFailure)?;
        if rec.status != bridge_core::task_store::TaskRecordStatus::Working
            || rec.workflow_spec_json.as_deref().is_none_or(str::is_empty)
            || !locator.belongs_to(&rec.id)
            || locator.telemetry_unavailable.is_some()
            || reservation.reservation.task_id.as_ref() != Some(&rec.id)
            || reservation.reservation.workflow != rec.workflow
            || reservation.reservation.identity != locator.identity
            || locator.identity.ordinal != 0
            || locator.identity.parent_attempt_id.is_some()
        {
            return Err(BridgeError::StoreFailure);
        }
        let marker = bridge_core::task_store::validate_atomic_v3_admission_marker(
            rec,
            locator,
            reservation,
        )?;
        let mut flights = HashSet::with_capacity(reservation.nodes.len());
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        let cleanup_rows = reservation
            .nodes
            .iter()
            .map(|node| {
                if !flights.insert(node.resource_flight_id.as_str()) {
                    return Err(BridgeError::StoreFailure);
                }
                let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::pending(
                    node.resource_flight_id.clone(),
                );
                cleanup
                    .validate_for_attempt(&locator.identity.attempt_id, &node.resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
                let cleanup_json = String::from_utf8(
                    cleanup
                        .encode_canonical()
                        .map_err(|_| BridgeError::StoreFailure)?,
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                Ok::<_, BridgeError>((node.resource_flight_id.as_str().to_owned(), cleanup_json))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let json = serde_json::to_string(locator).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        for node in &reservation.nodes {
            let existing_flight: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM task_node_terminals_v3 WHERE resource_flight_id=?1 LIMIT 1",
                    rusqlite::params![node.resource_flight_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| BridgeError::StoreFailure)?;
            if existing_flight.is_some() {
                return Err(BridgeError::StoreFailure);
            }
        }
        tx.execute(
            "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                               last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                               journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                rec.status.as_str(),
                rec.result,
                rec.error,
                rec.created_ms,
                rec.updated_ms,
                rec.last_artifact_ms,
                rec.input,
                rec.workflow_spec_json,
                i64::from(rec.resume_attempts),
                rec.session_cwd,
                rec.batch_id.as_ref().map(|b| b.as_str()),
                rec.item_id,
                rec.artifacts_purged_at
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                rec.id.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO task_attempt_locators(task_id, locator_json) VALUES(?1, ?2)",
            rusqlite::params![rec.id.as_str(), json],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let mut insert = tx
            .prepare(
                "INSERT INTO task_node_terminals_v3(
                    task_id, attempt_id, node_id, resource_flight_id,
                    primary_json, cleanup_json, primary_seq, cleanup_seq
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL)",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        for (node, (flight, cleanup_json)) in reservation.nodes.iter().zip(&cleanup_rows) {
            let changed = insert
                .execute(rusqlite::params![
                    rec.id.as_str(),
                    locator.identity.attempt_id.as_str(),
                    node.node.as_str(),
                    flight,
                    placeholder.as_str(),
                    cleanup_json
                ])
                .map_err(|_| BridgeError::StoreFailure)?;
            if changed != 1 {
                return Err(BridgeError::StoreFailure);
            }
        }
        drop(insert);
        tx.execute(
            "INSERT INTO task_v3_atomic_admissions(
                 task_id, attempt_id, workflow_snapshot_json, roster_json)
             VALUES(?1, ?2, ?3, ?4)",
            rusqlite::params![
                rec.id.as_str(),
                locator.identity.attempt_id.as_str(),
                marker.workflow_snapshot_json,
                marker.roster_json,
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)
    }

    async fn set_terminal(
        &self,
        id: &TaskId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        updated_ms: i64,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE tasks SET status=?2, result=?3, error=?4, updated_ms=?5,
                    terminal_projection_ready=1, terminal_projection_attempt_id=NULL,
                    terminal_projection_json=NULL WHERE id=?1 AND terminal_projection_ready=1",
                rusqlite::params![
                    id.as_str(),
                    status.as_str(),
                    result,
                    error,
                    durable_retention_ms(updated_ms)
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        Ok(())
    }

    async fn put_attempt_locator(
        &self,
        task: &TaskId,
        locator: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<(), BridgeError> {
        if !locator.belongs_to(task) {
            return Err(BridgeError::StoreFailure);
        }
        let json = serde_json::to_string(locator).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                task.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let changed = tx
            .execute(
                "INSERT INTO task_attempt_locators(task_id, locator_json) VALUES(?1, ?2)",
                rusqlite::params![task.as_str(), json],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)
    }

    async fn mark_attempt_telemetry_unavailable(
        &self,
        task: &TaskId,
        attempt: &bridge_core::ids::AttemptId,
        reason: bridge_core::workflow_history::LedgerUnavailableReason,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        settle_served_attempt_unavailable(&tx, task, attempt, reason)
            .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)
    }

    async fn get_attempt_locator(
        &self,
        task: &TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskAttemptLocator>, BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let json: Option<String> = conn
            .query_row(
                "SELECT locator_json FROM task_attempt_locators WHERE task_id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        json.map(|value| serde_json::from_str(&value).map_err(|_| BridgeError::StoreFailure))
            .transpose()
    }

    async fn terminal_attempts_with_telemetry_markers(
        &self,
    ) -> Result<Vec<bridge_core::ids::AttemptId>, BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let mut statement = conn
            .prepare(
                "SELECT t.id, l.locator_json
                 FROM tasks t
                 JOIN task_attempt_locators l ON l.task_id=t.id
                 WHERE t.status IN ('completed','failed','canceled','interrupted')
                   AND t.terminal_projection_ready=1
                 ORDER BY t.id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut attempts = Vec::new();
        for row in rows {
            let (task_id, locator_json) = row.map_err(|_| BridgeError::StoreFailure)?;
            let task = TaskId::parse(task_id).map_err(|_| BridgeError::StoreFailure)?;
            let locator: bridge_core::task_store::TaskAttemptLocator =
                serde_json::from_str(&locator_json).map_err(|_| BridgeError::StoreFailure)?;
            if !locator.belongs_to(&task) {
                return Err(BridgeError::StoreFailure);
            }
            if locator.telemetry_unavailable.is_some() {
                attempts.push(locator.identity.attempt_id);
            }
        }
        Ok(attempts)
    }

    async fn get(
        &self,
        id: &TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at, terminal_projection_ready
                 FROM tasks WHERE id=?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![id.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        match rows.next().map_err(|_| BridgeError::StoreFailure)? {
            None => Ok(None),
            Some(row) => {
                let task = row_to_task(row)?;
                Ok(Some(project_task_record(
                    task,
                    row.get(15).map_err(|_| BridgeError::StoreFailure)?,
                )?))
            }
        }
    }

    async fn list(
        &self,
        limit: usize,
    ) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at, terminal_projection_ready
                 FROM tasks ORDER BY updated_ms DESC LIMIT ?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![limit as i64])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            let task = row_to_task(row)?;
            out.push(project_task_record(
                task,
                row.get(15).map_err(|_| BridgeError::StoreFailure)?,
            )?);
        }
        Ok(out)
    }

    async fn sweep_interrupted(&self, updated_ms: i64) -> Result<u64, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE tasks SET status='interrupted', error='interrupted (serve restarted)', updated_ms=?1
                 WHERE status='working'",
                rusqlite::params![durable_retention_ms(updated_ms)],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n as u64)
    }
    async fn cancel_if_working(&self, id: &TaskId, updated_ms: i64) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE tasks SET status='canceled', updated_ms=?1 WHERE id=?2 AND status='working'",
                rusqlite::params![durable_retention_ms(updated_ms), id.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n > 0)
    }
    async fn put_node_checkpoint(
        &self,
        task: &TaskId,
        node: &NodeId,
        output: &str,
        ok: bool,
        ts: i64,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let artifact_ms = durable_retention_ms((self.now_ms)());
        if bump_last_artifact_sql(&tx, task, artifact_ms)? == 0 {
            return Err(BridgeError::StoreFailure);
        }
        tx.execute(
            "INSERT INTO task_node_checkpoints(task_id, node_id, output, ok, ts)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![task.as_str(), node.as_str(), output, ok as i64, ts],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn node_checkpoints(
        &self,
        task: &TaskId,
    ) -> Result<
        Vec<(
            NodeId,
            String,
            bool,
            Option<bridge_core::orch::UsageSnapshot>,
        )>,
        BridgeError,
    > {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT node_id, output, ok, usage_json FROM task_node_checkpoints WHERE task_id=?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            let node_s: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
            let output: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
            let ok_i: i64 = row.get(2).map_err(|_| BridgeError::StoreFailure)?;
            let usage_s: Option<String> = row.get(3).map_err(|_| BridgeError::StoreFailure)?;
            let usage = usage_s
                .map(|s| serde_json::from_str::<bridge_core::orch::UsageSnapshot>(&s))
                .transpose()
                .map_err(|_| BridgeError::StoreFailure)?;
            let node = NodeId::parse(node_s).map_err(|_| BridgeError::StoreFailure)?;
            out.push((node, output, ok_i != 0, usage));
        }
        Ok(out)
    }

    async fn claim_resume_attempt(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        use bridge_core::task_store::ResumeClaim;
        let conn = self.conn.lock().unwrap();
        // `new_unchecked` takes `&Connection`; the enclosing mutex serializes transactions.
        let tx = immediate_transaction(&conn)?;
        let current: Option<i64> = tx
            .query_row(
                "SELECT resume_attempts FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let current = current.ok_or(BridgeError::StoreFailure)?;
        if current >= cap as i64 {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(ResumeClaim::Exhausted);
        }
        let new_val = current + 1;
        tx.execute(
            "UPDATE tasks SET resume_attempts=?1, last_resume_ms=?2 WHERE id=?3",
            rusqlite::params![new_val, now_ms, task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(ResumeClaim::Resumable {
            attempt: new_val as u32,
        })
    }

    async fn claim_resume_attempt_with_locator(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
        expected: &bridge_core::task_store::TaskAttemptLocator,
        next: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        self.claim_resume_attempt_with_locator_inner(task, cap, now_ms, expected, next, None)
    }
    async fn claim_recovery_attempt(
        &self,
        observed: &bridge_core::task_store::TaskRecord,
        cap: u32,
        now_ms: i64,
        expected: &bridge_core::task_store::TaskAttemptLocator,
        next: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        if observed.status != bridge_core::task_store::TaskRecordStatus::Working {
            return Err(BridgeError::StoreFailure);
        }
        let _boot = self.recovery.boot.lock().await;
        self.claim_resume_attempt_with_locator_inner(
            &observed.id,
            cap,
            now_ms,
            expected,
            next,
            Some(observed.resume_attempts),
        )
    }

    async fn working_tasks(&self) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at
                 FROM tasks WHERE status='working'",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt.query([]).map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            out.push(row_to_task(row)?);
        }
        Ok(out)
    }

    async fn upsert_turn_finished(
        &self,
        row: &bridge_core::task_store::TurnLogFinished,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let artifact_ms = durable_retention_ms((self.now_ms)());
        if let Some(task) = row.ctx.task_id.as_ref() {
            let _ = bump_last_artifact_sql(&tx, task, artifact_ms)?;
        }
        let (outcome, failure_class) =
            bridge_core::task_store::turn_log_outcome_strings(&row.outcome);
        tx.execute(
            "INSERT INTO turn_log(
                turn_id, session_id, task_id, workflow, node, attempt, agent, model, effort, mode,
                prompt_id, started_ms, completed_ms, latency_ms, ttft_ms, outcome, failure_class,
                traceparent, usage_finalization_kind
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 'pending')
             ON CONFLICT(turn_id) DO UPDATE SET
                session_id=excluded.session_id,
                task_id=excluded.task_id,
                workflow=excluded.workflow,
                node=excluded.node,
                attempt=excluded.attempt,
                agent=excluded.agent,
                model=excluded.model,
                effort=excluded.effort,
                mode=excluded.mode,
                prompt_id=excluded.prompt_id,
                started_ms=excluded.started_ms,
                completed_ms=excluded.completed_ms,
                latency_ms=excluded.latency_ms,
                ttft_ms=excluded.ttft_ms,
                outcome=excluded.outcome,
                failure_class=excluded.failure_class,
                traceparent=excluded.traceparent",
            rusqlite::params![
                row.ctx.turn_id.as_str(),
                row.ctx.session_id.as_str(),
                row.ctx.task_id.as_ref().map(|t| t.as_str()),
                row.ctx.workflow,
                row.ctx.node,
                row.ctx.attempt as i64,
                row.ctx.agent,
                row.ctx.model,
                row.ctx.effort,
                row.ctx.mode,
                row.ctx.prompt_id,
                row.started_ms,
                row.completed_ms,
                row.latency.as_millis() as i64,
                row.ttft.map(|d| d.as_millis() as i64),
                outcome,
                failure_class,
                traceparent_to_string(&row.ctx.traceparent),
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn finalize_turn_usage(
        &self,
        row: &bridge_core::task_store::TurnLogFinalized,
    ) -> Result<(), BridgeError> {
        use bridge_core::task_store::TurnUsageFinalization;

        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let persistence_ms = durable_retention_ms((self.now_ms)());
        let (expected_kind, n) = match &row.finalization {
            TurnUsageFinalization::Usage(usage) => {
                let term = usage.terminal.as_ref();
                let cost = usage.cost.as_ref();
                let n = tx
                    .execute(
                        "UPDATE turn_log SET
                            input_tokens=COALESCE(?2, input_tokens),
                            output_tokens=COALESCE(?3, output_tokens),
                            thought_tokens=COALESCE(?4, thought_tokens),
                            cached_read_tokens=COALESCE(?5, cached_read_tokens),
                            cached_write_tokens=COALESCE(?6, cached_write_tokens),
                            cost_amount=COALESCE(?7, cost_amount),
                            cost_currency=COALESCE(?8, cost_currency),
                            usage_finalized_ms=?9,
                            usage_finalization_kind='usage',
                            total_tokens=COALESCE(?10, total_tokens)
                         WHERE turn_id=?1
                           AND completed_ms IS NOT NULL
                           AND usage_finalized_ms IS NULL",
                        rusqlite::params![
                            row.ctx.turn_id.as_str(),
                            term.and_then(|t| t.input_tokens).map(|v| v as i64),
                            term.and_then(|t| t.output_tokens).map(|v| v as i64),
                            term.and_then(|t| t.thought_tokens).map(|v| v as i64),
                            term.and_then(|t| t.cached_read_tokens).map(|v| v as i64),
                            term.and_then(|t| t.cached_write_tokens).map(|v| v as i64),
                            cost.map(|c| c.amount),
                            cost.map(|c| c.currency.as_str()),
                            persistence_ms,
                            term.map(|t| t.total_tokens as i64),
                        ],
                    )
                    .map_err(|_| BridgeError::StoreFailure)?;
                ("usage", n)
            }
            TurnUsageFinalization::NoUsage => {
                let n = tx
                    .execute(
                        "UPDATE turn_log SET
                            usage_finalized_ms=?2,
                            usage_finalization_kind='no_usage'
                         WHERE turn_id=?1
                           AND completed_ms IS NOT NULL
                           AND usage_finalized_ms IS NULL
                           AND total_tokens IS NULL
                           AND input_tokens IS NULL
                           AND output_tokens IS NULL
                           AND thought_tokens IS NULL
                           AND cached_read_tokens IS NULL
                           AND cached_write_tokens IS NULL
                           AND cost_amount IS NULL
                           AND cost_currency IS NULL",
                        rusqlite::params![row.ctx.turn_id.as_str(), persistence_ms],
                    )
                    .map_err(|_| BridgeError::StoreFailure)?;
                ("no_usage", n)
            }
        };

        if n == 0 {
            let current: Option<String> = tx
                .query_row(
                    "SELECT usage_finalization_kind FROM turn_log
                     WHERE turn_id=?1 AND usage_finalized_ms IS NOT NULL",
                    rusqlite::params![row.ctx.turn_id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|_| BridgeError::StoreFailure)?;
            if current.as_deref() == Some(expected_kind) {
                tx.commit().map_err(|_| BridgeError::StoreFailure)?;
                return Ok(());
            }
            return Err(BridgeError::StoreFailure);
        }

        let task_id: Option<String> = tx
            .query_row(
                "SELECT task_id FROM turn_log WHERE turn_id=?1",
                rusqlite::params![row.ctx.turn_id.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?
            .flatten();
        if let Some(task_id) = task_id {
            let task = TaskId::parse(task_id).map_err(|_| BridgeError::StoreFailure)?;
            let _ = bump_last_artifact_sql(&tx, &task, persistence_ms)?;
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn turn_log_rows(&self) -> Result<Vec<bridge_core::task_store::TurnLogRow>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let sql = format!("{TURN_LOG_SELECT} ORDER BY turn_id");
        let mut stmt = conn.prepare(&sql).map_err(|_| BridgeError::StoreFailure)?;
        let rows = stmt
            .query_map([], row_to_turn_log_row)
            .map_err(|_| BridgeError::StoreFailure)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(rows)
    }

    async fn turn_log_row(
        &self,
        turn_id: &bridge_core::ids::TurnId,
    ) -> Result<Option<bridge_core::task_store::TurnLogRow>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let sql = format!("{TURN_LOG_SELECT} WHERE turn_id=?1");
        conn.query_row(
            &sql,
            rusqlite::params![turn_id.as_str()],
            row_to_turn_log_row,
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)
    }

    async fn turn_log_rows_for_task(
        &self,
        task: &TaskId,
        limit: usize,
    ) -> Result<Vec<bridge_core::task_store::TurnLogRow>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let sql =
            format!("{TURN_LOG_SELECT} WHERE task_id=?1 ORDER BY completed_ms, turn_id LIMIT ?2");
        let mut stmt = conn.prepare(&sql).map_err(|_| BridgeError::StoreFailure)?;
        let rows = stmt
            .query_map(
                rusqlite::params![task.as_str(), limit as i64],
                row_to_turn_log_row,
            )
            .map_err(|_| BridgeError::StoreFailure)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(rows)
    }

    async fn turn_log_usage_for_task(
        &self,
        task: &TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskUsageAgg>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let (
            rows,
            input_tokens,
            output_tokens,
            thought_tokens,
            cached_read_tokens,
            cached_write_tokens,
            sum_cost_amount,
            distinct_currency_count,
            min_cost_currency,
            at_ms,
            total_tokens,
        ): (
            i64,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<f64>,
            i64,
            Option<String>,
            Option<i64>,
            Option<i64>,
        ) = conn
            .query_row(
                "SELECT COUNT(*),
                    CASE WHEN COUNT(input_tokens) = COUNT(*) THEN SUM(input_tokens) ELSE NULL END,
                    CASE WHEN COUNT(output_tokens) = COUNT(*) THEN SUM(output_tokens) ELSE NULL END,
                    SUM(thought_tokens),
                    SUM(cached_read_tokens),
                    SUM(cached_write_tokens),
                    SUM(cost_amount),
                    COUNT(DISTINCT cost_currency),
                    MIN(cost_currency),
                    MAX(completed_ms),
                    SUM(COALESCE(total_tokens,
                        CASE WHEN input_tokens IS NOT NULL OR output_tokens IS NOT NULL
                             THEN COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0)
                             ELSE NULL END))
             FROM turn_log WHERE task_id=?1",
                rusqlite::params![task.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                    ))
                },
            )
            .map_err(|_| BridgeError::StoreFailure)?;

        if rows == 0 {
            return Ok(None);
        }

        let cost = if distinct_currency_count == 1 {
            match (sum_cost_amount, min_cost_currency) {
                (Some(amount), Some(currency)) => {
                    Some(bridge_core::orch::UsageCost { amount, currency })
                }
                _ => None,
            }
        } else {
            None
        };

        Ok(Some(bridge_core::task_store::TaskUsageAgg {
            rows: rows as u64,
            total_tokens: total_tokens.map(|v| v as u64),
            input_tokens: input_tokens.map(|v| v as u64),
            output_tokens: output_tokens.map(|v| v as u64),
            thought_tokens: thought_tokens.map(|v| v as u64),
            cached_read_tokens: cached_read_tokens.map(|v| v as u64),
            cached_write_tokens: cached_write_tokens.map(|v| v as u64),
            cost,
            at_ms: at_ms.unwrap_or(0),
        }))
    }

    async fn latest_turn_log_row_for_session(
        &self,
        session: &bridge_core::ids::ContextId,
    ) -> Result<Option<bridge_core::task_store::TurnLogRow>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "{TURN_LOG_SELECT} WHERE session_id=?1 ORDER BY completed_ms DESC, turn_id DESC LIMIT 1"
        );
        conn.query_row(
            &sql,
            rusqlite::params![session.as_str()],
            row_to_turn_log_row,
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)
    }

    async fn create_batch(
        &self,
        rec: &bridge_core::task_store::BatchRecord,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO batch(id, workflow, concurrency, total, status, items_json, error,
                               created_ms, updated_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                rec.concurrency as i64,
                rec.total as i64,
                batch_status_as_str(rec.status),
                rec.items_json,
                rec.error,
                rec.created_ms,
                rec.updated_ms
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn get_batch(
        &self,
        id: &bridge_core::ids::BatchId,
    ) -> Result<Option<bridge_core::task_store::BatchRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, concurrency, total, status, items_json, error,
                        created_ms, updated_ms
                 FROM batch WHERE id=?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![id.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        match rows.next().map_err(|_| BridgeError::StoreFailure)? {
            None => Ok(None),
            Some(row) => Ok(Some(row_to_batch(row)?)),
        }
    }

    async fn list_batches(
        &self,
        limit: usize,
    ) -> Result<Vec<bridge_core::task_store::BatchRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, concurrency, total, status, items_json, error,
                        created_ms, updated_ms
                 FROM batch ORDER BY updated_ms DESC LIMIT ?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![limit as i64])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            out.push(row_to_batch(row)?);
        }
        Ok(out)
    }

    async fn active_batches(
        &self,
    ) -> Result<Vec<bridge_core::task_store::BatchRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, concurrency, total, status, items_json, error,
                        created_ms, updated_ms
                 FROM batch WHERE status IN ('working','canceling')",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt.query([]).map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            out.push(row_to_batch(row)?);
        }
        Ok(out)
    }

    async fn batch_children(
        &self,
        id: &bridge_core::ids::BatchId,
    ) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at, terminal_projection_ready
                 FROM tasks WHERE batch_id=?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![id.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            let task = row_to_task(row)?;
            out.push(project_task_record(
                task,
                row.get(15).map_err(|_| BridgeError::StoreFailure)?,
            )?);
        }
        Ok(out)
    }

    async fn claim_batch_child(
        &self,
        batch: &bridge_core::ids::BatchId,
        item: &str,
        rec: &bridge_core::task_store::TaskRecord,
    ) -> Result<bridge_core::task_store::ChildClaim, BridgeError> {
        use bridge_core::task_store::{ChildClaim, TaskRecordStatus};

        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|_| BridgeError::StoreFailure)?;
        let result = (|| -> rusqlite::Result<ChildClaim> {
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, status FROM tasks WHERE batch_id=?1 AND item_id=?2",
                    rusqlite::params![batch.as_str(), item],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((_id, status)) = existing {
                conn.execute_batch("COMMIT;")?;
                return Ok(if status == TaskRecordStatus::Working.as_str() {
                    ChildClaim::ExistingWorking
                } else {
                    ChildClaim::ExistingTerminal
                });
            }

            conn.execute(
                "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                                   last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                                   journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
                rusqlite::params![
                    rec.id.as_str(),
                    rec.workflow,
                    TaskRecordStatus::Working.as_str(),
                    rec.result,
                    rec.error,
                    rec.created_ms,
                    rec.updated_ms,
                    rec.last_artifact_ms,
                    rec.input,
                    rec.workflow_spec_json,
                    rec.resume_attempts as i64,
                    rec.session_cwd,
                    batch.as_str(),
                    item,
                    rec.artifacts_purged_at
                ],
            )?;
            conn.execute_batch("COMMIT;")?;
            Ok(ChildClaim::Created)
        })();

        match result {
            Ok(claim) => Ok(claim),
            Err(_) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(BridgeError::StoreFailure)
            }
        }
    }

    async fn claim_batch_child_with_locator(
        &self,
        batch: &bridge_core::ids::BatchId,
        item: &str,
        rec: &bridge_core::task_store::TaskRecord,
        locator: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<bridge_core::task_store::ChildClaim, BridgeError> {
        use bridge_core::task_store::{ChildClaim, TaskRecordStatus};
        if !locator.belongs_to(&rec.id) {
            return Err(BridgeError::StoreFailure);
        }
        let locator_json = serde_json::to_string(locator).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT status FROM tasks WHERE batch_id=?1 AND item_id=?2",
                rusqlite::params![batch.as_str(), item],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        if let Some(status) = existing {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(if status == TaskRecordStatus::Working.as_str() {
                ChildClaim::ExistingWorking
            } else {
                ChildClaim::ExistingTerminal
            });
        }
        tx.execute(
            "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                               last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                               journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                TaskRecordStatus::Working.as_str(),
                rec.result,
                rec.error,
                rec.created_ms,
                rec.updated_ms,
                rec.last_artifact_ms,
                rec.input,
                rec.workflow_spec_json,
                i64::from(rec.resume_attempts),
                rec.session_cwd,
                batch.as_str(),
                item,
                rec.artifacts_purged_at
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                rec.id.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO task_attempt_locators(task_id, locator_json) VALUES(?1, ?2)",
            rusqlite::params![rec.id.as_str(), locator_json],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(ChildClaim::Created)
    }

    async fn cancel_batch_if_working(
        &self,
        id: &bridge_core::ids::BatchId,
        ts: i64,
    ) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE batch SET status='canceling', updated_ms=?1
                 WHERE id=?2 AND status='working'",
                rusqlite::params![durable_retention_ms(ts), id.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n > 0)
    }

    async fn settle_batch_if_status(
        &self,
        id: &bridge_core::ids::BatchId,
        expect: bridge_core::task_store::BatchStatus,
        new: bridge_core::task_store::BatchStatus,
        ts: i64,
    ) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE batch SET status=?1, updated_ms=?2 WHERE id=?3 AND status=?4",
                rusqlite::params![
                    batch_status_as_str(new),
                    durable_retention_ms(ts),
                    id.as_str(),
                    batch_status_as_str(expect)
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n > 0)
    }

    async fn fail_batch_if_status(
        &self,
        id: &bridge_core::ids::BatchId,
        expect: bridge_core::task_store::BatchStatus,
        error: &str,
        ts: i64,
    ) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE batch SET status='failed', error=?1, updated_ms=?2
                 WHERE id=?3 AND status=?4",
                rusqlite::params![
                    error,
                    durable_retention_ms(ts),
                    id.as_str(),
                    batch_status_as_str(expect)
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n > 0)
    }

    async fn record_node_started(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        ts: i64,
    ) -> Result<i64, BridgeError> {
        self.record_node_started_with_selection(task, node, operation_id, ts, None)
            .await
    }

    async fn record_node_started_with_selection(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        ts: i64,
        selection: Option<&bridge_core::domain::EffectiveConfig>,
    ) -> Result<i64, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        // Allocate seq by bumping last_event_seq.
        let n = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        // Upsert start row — resume re-emits are allowed.
        tx.execute(
            "INSERT INTO task_node_starts(task_id, node_id, seq, ts)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(task_id, node_id) DO UPDATE SET seq=excluded.seq, ts=excluded.ts",
            rusqlite::params![task.as_str(), node.as_str(), seq, ts],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::NodeStarted {
                node: node.as_str().to_string(),
                selection: selection.cloned(),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    #[allow(clippy::too_many_arguments)]
    async fn put_node_checkpoint_sequenced(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        output: &str,
        ok: bool,
        ts: i64,
        usage: Option<&bridge_core::orch::UsageSnapshot>,
    ) -> Result<i64, BridgeError> {
        let usage_json = usage
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        // Allocate seq.
        let n = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        // Plain INSERT (write-once per W3b; PK enforces uniqueness).
        tx.execute(
            "INSERT INTO task_node_checkpoints(task_id, node_id, output, ok, ts, seq, usage_json)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                task.as_str(),
                node.as_str(),
                output,
                ok as i64,
                ts,
                seq,
                usage_json
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        // Remove the start row — the node is no longer in-progress.
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::NodeFinished {
                node: node.as_str().to_string(),
                ok,
                output: output.to_string(),
                usage: usage.cloned(),
                terminal_json: None,
                policy_trigger_json: None,
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn complete_candidate_v1(
        &self,
        task: &TaskId,
        node: &NodeId,
        expected: &bridge_core::task_store::CandidateProgressV1,
        next: &bridge_core::task_store::CandidateProgressV1,
        operation: &OperationId,
        ts: i64,
    ) -> Result<bridge_core::task_store::CandidatePublicationV1, BridgeError> {
        self.complete_candidate_v2(task, node, expected, next, operation, ts, None, None)
            .await
    }

    async fn complete_candidate_v2(
        &self,
        task: &TaskId,
        node: &NodeId,
        expected: &bridge_core::task_store::CandidateProgressV1,
        next: &bridge_core::task_store::CandidateProgressV1,
        operation: &OperationId,
        ts: i64,
        terminal_json: Option<&str>,
        policy_trigger_json: Option<&str>,
    ) -> Result<bridge_core::task_store::CandidatePublicationV1, BridgeError> {
        use bridge_core::task_store::CandidatePublicationV1;
        next.validate()?;
        let output = next
            .terminal
            .as_ref()
            .ok_or(BridgeError::InvalidStateTransition)?;
        let bytes = serde_json::to_string(next).map_err(|_| BridgeError::StoreFailure)?;
        self.with_usage_conn(|usage| {
            let usage = immediate_transaction(usage)?;
            let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
            let tx = immediate_transaction(&conn)?;
            let stored: String = tx.query_row(
                "SELECT progress_json FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(), node.as_str()], |r| r.get(0),
            ).map_err(|_| BridgeError::StoreFailure)?;
            let old = serde_json::from_str(&stored).map_err(|_| BridgeError::StoreFailure)?;
            candidate_evidence_v1(&tx, &usage, task, node, &old)?;
            let usage_json = output.usage.as_ref().map(serde_json::to_string).transpose()
                .map_err(|_| BridgeError::StoreFailure)?;
            if old == *next {
                prepare_checkpoint_v2(&tx, task, node, &output.output, output.ok,
                    usage_json.as_deref(), terminal_json, policy_trigger_json)?
                    .ok_or(BridgeError::StoreFailure)?;
                return Ok(CandidatePublicationV1::Replayed);
            }
            if old != *expected { return Err(BridgeError::InvalidStateTransition); }
            next.follows(&old)?;
            if next.visits != expected.visits { return Err(BridgeError::InvalidStateTransition); }
            if prepare_checkpoint_v2(&tx, task, node, &output.output, output.ok,
                usage_json.as_deref(), terminal_json, policy_trigger_json)?.is_some() {
                return Err(BridgeError::InvalidStateTransition);
            }
            let seq: i64 = tx.query_row(
                "UPDATE tasks SET last_event_seq=last_event_seq+1,
                 last_artifact_ms=MAX(COALESCE(last_artifact_ms,?2),?2) WHERE id=?1 RETURNING last_event_seq",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())], |r| r.get(0),
            ).map_err(|_| BridgeError::StoreFailure)?;
            tx.execute(
                "INSERT INTO task_node_checkpoints(task_id,node_id,output,ok,ts,seq,usage_json,terminal_json,policy_trigger_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                rusqlite::params![task.as_str(),node.as_str(),output.output,i64::from(output.ok),ts,seq,usage_json,terminal_json,policy_trigger_json],
            ).map_err(|_| BridgeError::StoreFailure)?;
            tx.execute("DELETE FROM task_node_starts WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(),node.as_str()]).map_err(|_| BridgeError::StoreFailure)?;
            insert_journal_event(&tx, task, &bridge_core::orch::OrchEvent {
                v: bridge_core::orch::ORCH_V, seq, ts_ms: ts, operation_id: operation.clone(),
                session: None, source: None,
                kind: bridge_core::orch::OrchEventKind::NodeFinished {
                    node: node.as_str().into(), ok: output.ok, output: output.output.clone(),
                    usage: output.usage.clone(), terminal_json: terminal_json.map(str::to_owned),
                    policy_trigger_json: policy_trigger_json.map(str::to_owned),
                },
            })?;
            tx.execute("UPDATE task_candidate_progress_v1 SET progress_json=?3 WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(),node.as_str(),bytes]).map_err(|_| BridgeError::StoreFailure)?;
            candidate_evidence_v1(&tx, &usage, task, node, next)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            Ok(CandidatePublicationV1::Applied)
        })
    }

    async fn candidate_progress_v1(
        &self,
        task: &TaskId,
        node: &NodeId,
    ) -> Result<Option<bridge_core::task_store::CandidateProgressV1>, BridgeError> {
        // Do not initialize accounting or add fields/rows for absent chains.
        let present: bool = self.conn.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2)",
            rusqlite::params![task.as_str(), node.as_str()], |r| r.get(0),
        ).map_err(|_| BridgeError::StoreFailure)?;
        if !present {
            return Ok(None);
        }
        self.with_usage_conn(|usage| {
            let usage = immediate_transaction(usage)?;
            let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
            let tx = immediate_transaction(&conn)?;
            let json: String = tx.query_row(
                "SELECT progress_json FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(), node.as_str()], |r| r.get(0),
            ).map_err(|_| BridgeError::StoreFailure)?;
            let progress = serde_json::from_str(&json).map_err(|_| BridgeError::StoreFailure)?;
            candidate_evidence_v1(&tx, &usage, task, node, &progress)?;
            Ok(Some(progress))
        })
    }

    async fn put_candidate_progress_v1(
        &self,
        task: &TaskId,
        node: &NodeId,
        expected: Option<&bridge_core::task_store::CandidateProgressV1>,
        next: &bridge_core::task_store::CandidateProgressV1,
    ) -> Result<bridge_core::task_store::CandidatePublicationV1, BridgeError> {
        use bridge_core::task_store::CandidatePublicationV1;
        next.validate()?;
        let encode = |value| serde_json::to_string(value).map_err(|_| BridgeError::StoreFailure);
        let bytes = encode(next)?;
        let expected = expected.map(encode).transpose()?;
        let publication = self.with_usage_conn(|usage| {
            let usage = immediate_transaction(usage)?;
            let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
            let tx = immediate_transaction(&conn)?;
            let old: Option<String> = tx.query_row(
                "SELECT progress_json FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(), node.as_str()], |row| row.get(0),
            ).optional().map_err(|_| BridgeError::StoreFailure)?;
            if old.as_ref() == Some(&bytes) { return Ok(CandidatePublicationV1::Replayed); }
            if old != expected { return Err(BridgeError::InvalidStateTransition); }
            if let Some(old) = old {
                let old = serde_json::from_str(&old).map_err(|_| BridgeError::StoreFailure)?;
                next.follows(&old)?;
                if next.visits.len() > old.visits.len() {
                    let current = candidate_evidence_v1(&tx, &usage, task, node, &old)?;
                    if next.visits.last().unwrap().owner != current {
                        return Err(BridgeError::InvalidStateTransition);
                    }
                }
            } else if !next.visits.is_empty() || next.terminal.is_some() {
                return Err(BridgeError::InvalidStateTransition);
            }
            tx.execute(
                "INSERT INTO task_candidate_progress_v1(task_id,node_id,progress_json) VALUES(?1,?2,?3)
                ON CONFLICT(task_id,node_id) DO UPDATE SET progress_json=excluded.progress_json",
                rusqlite::params![task.as_str(), node.as_str(), bytes],
            ).map_err(|_| BridgeError::StoreFailure)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            Ok(CandidatePublicationV1::Applied)
        })?;
        // Integration tests drop the consumer runtime at this durable boundary,
        // after releasing both transactions and before preparing another visit.
        #[cfg(feature = "recovery-test-hooks")]
        if publication == CandidatePublicationV1::Applied
            && next.visits.last().is_some_and(|v| v.rejection.is_some())
        {
            if let Some(reached) = self.pause_after_rejection.get() {
                reached.notify_one();
                std::future::pending::<()>().await;
            }
        }
        Ok(publication)
    }

    #[allow(clippy::too_many_arguments)]
    async fn put_node_checkpoint_sequenced_v2(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        output: &str,
        ok: bool,
        ts: i64,
        usage: Option<&bridge_core::orch::UsageSnapshot>,
        terminal_json: &str,
        policy_trigger_json: Option<&str>,
    ) -> Result<i64, BridgeError> {
        let usage_json = usage
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        if let Some(seq) = prepare_checkpoint_v2(
            &tx,
            task,
            node,
            output,
            ok,
            usage_json.as_deref(),
            Some(terminal_json),
            policy_trigger_json,
        )? {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(seq);
        }
        let changed = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO task_node_checkpoints(
                 task_id, node_id, output, ok, ts, seq, usage_json, terminal_json,
                 policy_trigger_json)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                task.as_str(),
                node.as_str(),
                output,
                i64::from(ok),
                ts,
                seq,
                usage_json,
                terminal_json,
                policy_trigger_json
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::NodeFinished {
                node: node.as_str().to_string(),
                ok,
                output: output.to_string(),
                usage: usage.cloned(),
                terminal_json: Some(terminal_json.to_owned()),
                policy_trigger_json: policy_trigger_json.map(str::to_owned),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn node_terminal_evidence(
        &self,
        task: &TaskId,
    ) -> Result<Vec<bridge_core::task_store::NodeTerminalEvidenceV1>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut statement = conn
            .prepare(
                "SELECT node_id, terminal_json FROM task_node_checkpoints
                 WHERE task_id=?1 AND terminal_json IS NOT NULL ORDER BY node_id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let rows = statement
            .query_map(rusqlite::params![task.as_str()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| BridgeError::StoreFailure)?;
        rows.map(|row| {
            let (node, terminal_json) = row.map_err(|_| BridgeError::StoreFailure)?;
            Ok(bridge_core::task_store::NodeTerminalEvidenceV1 {
                node: NodeId::parse(node).map_err(|_| BridgeError::StoreFailure)?,
                terminal_json,
            })
        })
        .collect()
    }

    async fn reserve_node_terminal_rows_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
        reservation: &bridge_core::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        reservation
            .validate()
            .map_err(|_| BridgeError::StoreFailure)?;
        if reservation.reservation.task_id.as_ref() != Some(task)
            || reservation.reservation.identity.attempt_id != *attempt
        {
            return Err(BridgeError::StoreFailure);
        }
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        let cleanup_rows = reservation
            .nodes
            .iter()
            .map(|node| {
                let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::pending(
                    node.resource_flight_id.clone(),
                );
                cleanup
                    .validate_for_attempt(attempt, &node.resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
                let cleanup_json = String::from_utf8(
                    cleanup
                        .encode_canonical()
                        .map_err(|_| BridgeError::StoreFailure)?,
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                Ok::<_, BridgeError>((node.resource_flight_id.as_str().to_owned(), cleanup_json))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let task_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        if task_exists != Some(1) {
            return Err(BridgeError::StoreFailure);
        }
        let existing: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2",
                rusqlite::params![task.as_str(), attempt.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if existing != 0 {
            return Err(BridgeError::StoreFailure);
        }
        for node in &reservation.nodes {
            let existing_flight: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM task_node_terminals_v3 WHERE resource_flight_id=?1 LIMIT 1",
                    rusqlite::params![node.resource_flight_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| BridgeError::StoreFailure)?;
            if existing_flight.is_some() {
                return Err(BridgeError::StoreFailure);
            }
        }
        let mut insert = tx
            .prepare(
                "INSERT INTO task_node_terminals_v3(
                    task_id, attempt_id, node_id, resource_flight_id,
                    primary_json, cleanup_json, primary_seq, cleanup_seq
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL)",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        for (node, (flight, cleanup_json)) in reservation.nodes.iter().zip(&cleanup_rows) {
            let changed = insert
                .execute(rusqlite::params![
                    task.as_str(),
                    attempt.as_str(),
                    node.node.as_str(),
                    flight,
                    placeholder.as_str(),
                    cleanup_json
                ])
                .map_err(|_| BridgeError::StoreFailure)?;
            if changed != 1 {
                return Err(BridgeError::StoreFailure);
            }
        }
        drop(insert);
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn put_node_primary_sequenced_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
        node: &NodeId,
        _operation_id: &OperationId,
        _ts: i64,
        primary_json: &str,
    ) -> Result<i64, BridgeError> {
        bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
            primary_json.as_bytes(),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let persisted: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT primary_json, primary_seq FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2 AND node_id=?3",
                rusqlite::params![task.as_str(), attempt.as_str(), node.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (persisted, persisted_seq) = persisted.ok_or(BridgeError::StoreFailure)?;
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        if persisted == primary_json {
            let seq = persisted_seq.ok_or(BridgeError::StoreFailure)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(seq);
        }
        if persisted != placeholder || persisted_seq.is_some() {
            return Err(BridgeError::StoreFailure);
        }
        let changed = tx
            .execute(
                "UPDATE tasks SET last_event_seq = last_event_seq + 1 WHERE id=?1",
                rusqlite::params![task.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let changed = tx
            .execute(
                "UPDATE task_node_terminals_v3
                 SET primary_json=?4, primary_seq=?5
                 WHERE task_id=?1 AND attempt_id=?2 AND node_id=?3
                   AND primary_json=?6 AND primary_seq IS NULL",
                rusqlite::params![
                    task.as_str(),
                    attempt.as_str(),
                    node.as_str(),
                    primary_json,
                    seq,
                    placeholder
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn settle_node_cleanup_sequenced_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
        node: &NodeId,
        _operation_id: &OperationId,
        _ts: i64,
        cleanup_json: &str,
    ) -> Result<i64, BridgeError> {
        let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
            cleanup_json.as_bytes(),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        if cleanup.cleanup.is_pending() {
            return Err(BridgeError::StoreFailure);
        }
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let persisted: Option<(String, Option<i64>, String)> = tx
            .query_row(
                "SELECT cleanup_json, cleanup_seq, resource_flight_id
                 FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2 AND node_id=?3",
                rusqlite::params![task.as_str(), attempt.as_str(), node.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (persisted, persisted_seq, resource_flight_id) =
            persisted.ok_or(BridgeError::StoreFailure)?;
        let resource_flight_id =
            bridge_core::resource_flight::ResourceFlightIdV1::parse(&resource_flight_id)
                .map_err(|_| BridgeError::StoreFailure)?;
        cleanup
            .validate_for_attempt(attempt, &resource_flight_id)
            .map_err(|_| BridgeError::StoreFailure)?;
        if persisted == cleanup_json {
            let seq = persisted_seq.ok_or(BridgeError::StoreFailure)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(seq);
        }
        let persisted_cleanup =
            bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
                persisted.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        persisted_cleanup
            .validate_for_attempt(attempt, &resource_flight_id)
            .map_err(|_| BridgeError::StoreFailure)?;
        if !persisted_cleanup.cleanup.is_pending() || persisted_seq.is_some() {
            return Err(BridgeError::StoreFailure);
        }
        let changed = tx
            .execute(
                "UPDATE tasks SET last_event_seq = last_event_seq + 1 WHERE id=?1",
                rusqlite::params![task.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let changed = tx
            .execute(
                "UPDATE task_node_terminals_v3
                 SET cleanup_json=?4, cleanup_seq=?5
                 WHERE task_id=?1 AND attempt_id=?2 AND node_id=?3
                   AND cleanup_json=?6 AND cleanup_seq IS NULL",
                rusqlite::params![
                    task.as_str(),
                    attempt.as_str(),
                    node.as_str(),
                    cleanup_json,
                    seq,
                    persisted
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn node_terminal_evidence_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
    ) -> Result<Vec<bridge_core::task_store::NodeTerminalEvidenceV3>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut statement = conn
            .prepare(
                "SELECT node_id, primary_json, cleanup_json, resource_flight_id,
                        primary_seq, cleanup_seq
                 FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2 ORDER BY node_id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let rows = statement
            .query_map(rusqlite::params![task.as_str(), attempt.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            })
            .map_err(|_| BridgeError::StoreFailure)?;
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        let mut evidence = Vec::new();
        let mut saw_reserved_row = false;
        for row in rows {
            let (node, primary_json, cleanup_json, resource_flight_id, primary_seq, cleanup_seq) =
                row.map_err(|_| BridgeError::StoreFailure)?;
            saw_reserved_row = true;
            let node = NodeId::parse(node).map_err(|_| BridgeError::StoreFailure)?;
            let resource_flight_id =
                bridge_core::resource_flight::ResourceFlightIdV1::parse(&resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
            let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
                cleanup_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            cleanup
                .validate_for_attempt(attempt, &resource_flight_id)
                .map_err(|_| BridgeError::StoreFailure)?;
            if primary_json == placeholder {
                if primary_seq.is_some() || cleanup_seq.is_some() {
                    return Err(BridgeError::StoreFailure);
                }
                continue;
            }
            bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
                primary_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            if primary_seq.is_none() {
                return Err(BridgeError::StoreFailure);
            }
            evidence.push(bridge_core::task_store::NodeTerminalEvidenceV3 {
                node,
                primary_json,
                cleanup_json,
            });
        }
        if saw_reserved_row {
            Ok(evidence)
        } else {
            Err(BridgeError::StoreFailure)
        }
    }

    async fn workflow_task_evidence(
        &self,
        task: &TaskId,
    ) -> Result<bridge_core::task_store::WorkflowTaskEvidenceV1, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(Option<String>, Option<String>, i64)> = conn
            .query_row(
                "SELECT workflow_outcome, policy_trigger_json, terminal_projection_ready
                 FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (outcome, policy_trigger_json, terminal_projection_ready) =
            row.ok_or(BridgeError::StoreFailure)?;
        let workflow_outcome = match terminal_projection_ready {
            0 => None,
            1 => outcome
                .as_deref()
                .map(parse_workflow_durable_outcome)
                .transpose()?,
            _ => return Err(BridgeError::StoreFailure),
        };
        Ok(bridge_core::task_store::WorkflowTaskEvidenceV1 {
            workflow_outcome,
            policy_trigger_json,
        })
    }

    async fn set_terminal_sequenced(
        &self,
        task: &TaskId,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
    ) -> Result<i64, BridgeError> {
        self.set_terminal_sequenced_inner(task, operation_id, status, result, error, ts, None)
    }
    async fn set_recovery_terminal(
        &self,
        observed: &bridge_core::task_store::TaskRecord,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
    ) -> Result<i64, BridgeError> {
        if observed.status != bridge_core::task_store::TaskRecordStatus::Working {
            return Err(BridgeError::StoreFailure);
        }
        self.set_terminal_sequenced_inner(
            &observed.id,
            operation_id,
            status,
            result,
            error,
            ts,
            Some(observed.resume_attempts),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_terminal_sequenced_pending(
        &self,
        task: &TaskId,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        attempt_id: &bridge_core::ids::AttemptId,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> Result<i64, BridgeError> {
        if !status.is_terminal() || terminal.validate().is_err() {
            return Err(BridgeError::StoreFailure);
        }
        let workflow_outcome =
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::parse_closed(
                &terminal.outcome,
            )
            .ok_or(BridgeError::StoreFailure)?;
        let expected_status = match workflow_outcome {
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
            | bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                bridge_core::task_store::TaskRecordStatus::Completed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed => {
                bridge_core::task_store::TaskRecordStatus::Failed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                bridge_core::task_store::TaskRecordStatus::Canceled
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                bridge_core::task_store::TaskRecordStatus::Interrupted
            }
        };
        if status != expected_status {
            return Err(BridgeError::StoreFailure);
        }
        let terminal_json =
            serde_json::to_string(terminal).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        let current: Option<(
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        )> = tx
            .query_row(
                "SELECT t.status, t.result, t.error, t.terminal_seq,
                        t.terminal_projection_ready, t.terminal_projection_attempt_id,
                        t.terminal_projection_json, t.workflow_outcome, l.locator_json
                 FROM tasks t
                 JOIN task_attempt_locators l ON l.task_id=t.id
                 WHERE t.id=?1",
                rusqlite::params![task.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (
            current_status,
            current_result,
            current_error,
            current_terminal_seq,
            ready,
            pending_attempt,
            pending_json,
            current_workflow_outcome,
            locator_json,
        ) = current.ok_or(BridgeError::StoreFailure)?;
        if !matches!(ready, 0 | 1) {
            return Err(BridgeError::StoreFailure);
        }
        let locator: bridge_core::task_store::TaskAttemptLocator =
            serde_json::from_str(&locator_json).map_err(|_| BridgeError::StoreFailure)?;
        if !locator.belongs_to(task) || locator.identity.attempt_id != *attempt_id {
            return Err(BridgeError::StoreFailure);
        }
        if ready == 0 {
            let prior: bridge_core::workflow_history::AttemptTerminal =
                serde_json::from_str(pending_json.as_deref().ok_or(BridgeError::StoreFailure)?)
                    .map_err(|_| BridgeError::StoreFailure)?;
            let compatible = current_status == status.as_str()
                && current_result.as_deref() == result
                && current_error.as_deref() == error
                && pending_attempt.as_deref() == Some(attempt_id.as_str())
                && current_workflow_outcome.as_deref() == Some(workflow_outcome.as_str())
                && prior == *terminal;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return compatible
                .then_some(current_terminal_seq.ok_or(BridgeError::StoreFailure)?)
                .ok_or(BridgeError::StoreFailure);
        }
        if current_status != "working"
            || current_terminal_seq.is_some()
            || pending_attempt.is_some()
            || pending_json.is_some()
            || current_workflow_outcome.is_some()
        {
            return Err(BridgeError::StoreFailure);
        }

        let changed = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq=last_event_seq+2,
                    last_artifact_ms=CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END,
                    status=?3, result=?4, error=?5, updated_ms=?6,
                    terminal_seq=last_event_seq+2,
                    terminal_projection_ready=0,
                    terminal_projection_attempt_id=?7,
                    terminal_projection_json=?8,
                    workflow_outcome=?9
                 WHERE id=?1 AND status='working' AND terminal_projection_ready=1",
                rusqlite::params![
                    task.as_str(),
                    durable_retention_ms((self.now_ms)()),
                    status.as_str(),
                    result,
                    error,
                    durable_retention_ms(ts),
                    attempt_id.as_str(),
                    terminal_json,
                    workflow_outcome.as_str(),
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT terminal_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1",
            rusqlite::params![task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::Terminal {
                status: bridge_core::task_store::terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_owned(),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    #[allow(clippy::too_many_arguments)]
    async fn compare_set_detached_terminal_v3(
        &self,
        task: &TaskId,
        attempt_id: &bridge_core::ids::AttemptId,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> Result<bridge_core::task_store::DetachedTerminalCas, BridgeError> {
        use bridge_core::task_store::DetachedTerminalCas;
        if !status.is_terminal() || terminal.validate().is_err() {
            return Err(BridgeError::StoreFailure);
        }
        let workflow_outcome =
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::parse_closed(
                &terminal.outcome,
            )
            .ok_or(BridgeError::StoreFailure)?;
        let expected_status = match workflow_outcome {
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
            | bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                bridge_core::task_store::TaskRecordStatus::Completed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed => {
                bridge_core::task_store::TaskRecordStatus::Failed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                bridge_core::task_store::TaskRecordStatus::Canceled
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                bridge_core::task_store::TaskRecordStatus::Interrupted
            }
        };
        if status != expected_status {
            return Err(BridgeError::StoreFailure);
        }
        let terminal_json =
            serde_json::to_string(terminal).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        let current: Option<(
            String,
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = tx
            .query_row(
                "SELECT t.status, t.workflow, t.result, t.error, t.terminal_seq,
                        t.terminal_projection_ready, t.terminal_projection_attempt_id,
                        t.terminal_projection_json, t.workflow_outcome, l.locator_json,
                        t.workflow_spec_json, a.workflow_snapshot_json, a.roster_json
                 FROM tasks t
                 JOIN task_attempt_locators l ON l.task_id=t.id
                 LEFT JOIN task_v3_atomic_admissions a
                   ON a.task_id=t.id AND a.attempt_id=?2
                 WHERE t.id=?1",
                rusqlite::params![task.as_str(), attempt_id.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                        row.get(12)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let Some((
            current_status,
            current_workflow,
            current_result,
            current_error,
            current_terminal_seq,
            ready,
            pending_attempt,
            pending_json,
            current_workflow_outcome,
            locator_json,
            workflow_spec_json,
            admission_snapshot_json,
            admission_roster_json,
        )) = current
        else {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        };
        if !matches!(ready, 0 | 1) {
            return Err(BridgeError::StoreFailure);
        }
        let locator: bridge_core::task_store::TaskAttemptLocator =
            serde_json::from_str(&locator_json).map_err(|_| BridgeError::StoreFailure)?;
        let Some(admission_snapshot_json) = admission_snapshot_json.as_deref() else {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        };
        let Some(admission_roster_json) = admission_roster_json.as_deref() else {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        };
        let snapshot = match bridge_core::run_spec::WorkflowSnapshotV3::decode(
            admission_snapshot_json.as_bytes(),
        ) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                tx.commit().map_err(|_| BridgeError::StoreFailure)?;
                return Ok(DetachedTerminalCas::Conflict);
            }
        };
        if !locator.belongs_to(task)
            || locator.identity.attempt_id != *attempt_id
            || workflow_spec_json.as_deref() != Some(admission_snapshot_json)
            || snapshot.attempt != locator.identity
            || snapshot.delivery_spec.graph.id.as_str() != current_workflow.as_str()
            || snapshot.predecessor_snapshot_digest.is_some()
            || snapshot.r2f1b.activation
                != bridge_core::execution_policy::DeadlineActivationV2::AutomaticR2f1b
        {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let rows = tx
            .prepare(
                "SELECT node_id, primary_json, cleanup_json, resource_flight_id,
                        primary_seq, cleanup_seq
                 FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2 ORDER BY node_id",
            )
            .map_err(|_| BridgeError::StoreFailure)?
            .query_map(
                rusqlite::params![task.as_str(), attempt_id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                    ))
                },
            )
            .map_err(|_| BridgeError::StoreFailure)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| BridgeError::StoreFailure)?;
        if rows.is_empty() {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let roster_json = serde_json::to_string(
            &rows
                .iter()
                .map(|(node, _, _, flight, _, _)| (node.clone(), flight.clone()))
                .collect::<Vec<_>>(),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        if admission_roster_json != roster_json.as_str() {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        for (_node, primary_json, cleanup_json, resource_flight_id, primary_seq, cleanup_seq) in
            &rows
        {
            let resource_flight_id =
                bridge_core::resource_flight::ResourceFlightIdV1::parse(resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
            let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
                cleanup_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            cleanup
                .validate_for_attempt(attempt_id, &resource_flight_id)
                .map_err(|_| BridgeError::StoreFailure)?;
            if primary_json == &placeholder {
                if primary_seq.is_some() || cleanup_seq.is_some() {
                    tx.commit().map_err(|_| BridgeError::StoreFailure)?;
                    return Ok(DetachedTerminalCas::Conflict);
                }
            } else {
                bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
                    primary_json.as_bytes(),
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                if primary_seq.is_none() {
                    tx.commit().map_err(|_| BridgeError::StoreFailure)?;
                    return Ok(DetachedTerminalCas::Conflict);
                }
            }
        }
        if ready == 0 || current_status != "working" {
            let compatible = current_status == status.as_str()
                && current_result.as_deref() == result
                && current_error.as_deref() == error
                && pending_attempt.as_deref() == Some(attempt_id.as_str())
                && pending_json.as_deref() == Some(terminal_json.as_str())
                && current_workflow_outcome.as_deref() == Some(workflow_outcome.as_str());
            let seq = current_terminal_seq.ok_or(BridgeError::StoreFailure)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(if compatible {
                DetachedTerminalCas::Replayed { seq }
            } else {
                DetachedTerminalCas::Conflict
            });
        }
        if current_terminal_seq.is_some()
            || pending_attempt.is_some()
            || pending_json.is_some()
            || current_workflow_outcome.is_some()
        {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let changed = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq=last_event_seq+2,
                    last_artifact_ms=CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END,
                    status=?3, result=?4, error=?5, updated_ms=?6,
                    terminal_seq=last_event_seq+2,
                    terminal_projection_ready=0,
                    terminal_projection_attempt_id=?7,
                    terminal_projection_json=?8,
                    workflow_outcome=?9
                 WHERE id=?1 AND status='working' AND terminal_projection_ready=1",
                rusqlite::params![
                    task.as_str(),
                    durable_retention_ms((self.now_ms)()),
                    status.as_str(),
                    result,
                    error,
                    durable_retention_ms(ts),
                    attempt_id.as_str(),
                    terminal_json,
                    workflow_outcome.as_str(),
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT terminal_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1",
            rusqlite::params![task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::Terminal {
                status: bridge_core::task_store::terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_owned(),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(DetachedTerminalCas::Applied { seq })
    }

    async fn pending_terminal_projection(
        &self,
        task: &TaskId,
    ) -> Result<Option<bridge_core::task_store::PendingTerminalProjection>, BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        conn.query_row(
            "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                    last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                    batch_id, item_id, artifacts_purged_at, terminal_seq,
                    terminal_projection_attempt_id, terminal_projection_json
             FROM tasks WHERE id=?1 AND terminal_projection_ready=0",
            rusqlite::params![task.as_str()],
            row_to_pending_terminal_projection,
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)?
        .transpose()
    }

    async fn pending_terminal_projections(
        &self,
    ) -> Result<Vec<bridge_core::task_store::PendingTerminalProjection>, BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let mut statement = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at, terminal_seq,
                        terminal_projection_attempt_id, terminal_projection_json
                 FROM tasks WHERE terminal_projection_ready=0 ORDER BY id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let rows = statement
            .query_map([], row_to_pending_terminal_projection)
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut pending = Vec::new();
        for row in rows {
            pending.push(row.map_err(|_| BridgeError::StoreFailure)??);
        }
        Ok(pending)
    }

    async fn mark_terminal_projection_ready(
        &self,
        task: &TaskId,
        attempt_id: &bridge_core::ids::AttemptId,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let changed = conn
            .execute(
                "UPDATE tasks SET terminal_projection_ready=1
                 WHERE id=?1 AND terminal_projection_ready=0
                   AND terminal_projection_attempt_id=?2",
                rusqlite::params![task.as_str(), attempt_id.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        Ok(())
    }

    async fn record_event_sequenced(
        &self,
        task: &TaskId,
        op: &OperationId,
        ts: i64,
        kind: bridge_core::orch::OrchEventKind,
    ) -> Result<i64, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let n = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: op.clone(),
            session: None,
            source: None,
            kind,
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn journal_from(
        &self,
        task: &TaskId,
        after_seq: i64,
    ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let pending_terminal_seq = terminal_projection_boundary(&conn, task)?;
        let mut stmt = conn
            .prepare(
                "SELECT seq, event_json FROM task_journal
                 WHERE task_id=?1 AND seq>?2 ORDER BY seq",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str(), after_seq])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            let seq: i64 = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
            let event_json: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
            if pending_terminal_seq.is_some_and(|terminal| seq >= terminal) {
                continue;
            }
            let mut event: bridge_core::orch::OrchEvent =
                serde_json::from_str(&event_json).map_err(|_| BridgeError::StoreFailure)?;
            event.seq = seq;
            out.push(event);
        }
        Ok(out)
    }

    async fn journal_fold_inputs(
        &self,
        task: &TaskId,
    ) -> Result<bridge_core::task_store::JournalFoldInputs, BridgeError> {
        use bridge_core::task_store::{JournalFoldInputs, JournalScalars, TaskRecordStatus};
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let (
            mut status_s,
            mut result,
            mut error,
            mut terminal_seq,
            mut cut_seq,
            complete_from_birth,
            terminal_projection_ready,
        ): (
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            i64,
            i64,
        ) = tx
            .query_row(
                "SELECT status, result, error, terminal_seq, last_event_seq,
                        journal_complete_from_birth, terminal_projection_ready
                 FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let pending_terminal_seq = match terminal_projection_ready {
            1 => None,
            0 => {
                let seq = terminal_seq.ok_or(BridgeError::StoreFailure)?;
                status_s = TaskRecordStatus::Working.as_str().to_owned();
                result = None;
                error = None;
                terminal_seq = None;
                cut_seq = seq.saturating_sub(1);
                Some(seq)
            }
            _ => return Err(BridgeError::StoreFailure),
        };

        let scalars = JournalScalars {
            status: TaskRecordStatus::parse(&status_s).ok_or(BridgeError::StoreFailure)?,
            result,
            error,
            terminal_seq,
            cut_seq,
        };
        let events = {
            let mut stmt = tx
                .prepare(
                    "SELECT seq, event_json FROM task_journal
                     WHERE task_id=?1 ORDER BY seq",
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut rows = stmt
                .query(rusqlite::params![task.as_str()])
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
                let seq: i64 = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                let event_json: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
                if pending_terminal_seq.is_some_and(|terminal| seq >= terminal) {
                    continue;
                }
                let mut event: bridge_core::orch::OrchEvent =
                    serde_json::from_str(&event_json).map_err(|_| BridgeError::StoreFailure)?;
                event.seq = seq;
                out.push(event);
            }
            out
        };
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(JournalFoldInputs {
            complete_from_birth: complete_from_birth != 0,
            scalars,
            events,
        })
    }

    async fn journal_jsonl_bounded(
        &self,
        task: &TaskId,
        max_events: usize,
        max_bytes: usize,
    ) -> Result<bridge_core::task_store::JournalRead, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let pending_terminal_seq = terminal_projection_boundary(&tx, task)?;

        let (events, bytes): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(CAST(event_json AS BLOB))+1),0)
                 FROM task_journal WHERE task_id=?1 AND (?2 IS NULL OR seq < ?2)",
                rusqlite::params![task.as_str(), pending_terminal_seq],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| BridgeError::StoreFailure)?;

        if events as usize > max_events || bytes as usize > max_bytes {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(bridge_core::task_store::JournalRead::TooLarge {
                events: events as u64,
                bytes: bytes as u64,
            });
        }

        let jsonl = {
            let mut stmt = tx
                .prepare(
                    "SELECT seq, event_json FROM task_journal
                 WHERE task_id=?1 AND (?2 IS NULL OR seq < ?2) ORDER BY seq",
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut rows = stmt
                .query(rusqlite::params![task.as_str(), pending_terminal_seq])
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut out = String::with_capacity(bytes as usize);
            while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
                let event_json: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
                out.push_str(&event_json);
                out.push('\n');
            }
            out
        };

        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(bridge_core::task_store::JournalRead::Body {
            jsonl,
            events: events as u64,
            bytes: bytes as u64,
        })
    }

    async fn node_checkpoint_nodes(&self, task: &TaskId) -> Result<Vec<NodeId>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT node_id FROM task_node_checkpoints
                 WHERE task_id=?1 ORDER BY COALESCE(seq, 0), ts, node_id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;

        let nodes = stmt
            .query_map(rusqlite::params![task.as_str()], |row| {
                let raw: String = row.get(0)?;
                NodeId::parse(raw).map_err(|_| rusqlite::Error::InvalidQuery)
            })
            .map_err(|_| BridgeError::StoreFailure)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| BridgeError::StoreFailure)?;

        Ok(nodes)
    }

    async fn node_checkpoint_output(
        &self,
        task: &TaskId,
        node: &NodeId,
        max_bytes: usize,
    ) -> Result<Option<bridge_core::task_store::NodeCheckpointOutput>, BridgeError> {
        // Saturate to i64::MAX: SQLite binds i64, and `max_bytes as i64` would wrap a huge
        // configured cap (usize near/above i64::MAX) to a negative value, making the
        // `<= ?3` gate reject every artifact. `[traces].artifact_max_bytes` only rejects 0.
        let max_bytes_i64 = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT
                (CASE WHEN length(CAST(output AS BLOB)) <= ?3 THEN output END),
                ok,
                usage_json,
                length(CAST(output AS BLOB))
             FROM task_node_checkpoints
             WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(), node.as_str(), max_bytes_i64],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;

        let Some((output, ok, usage_json, bytes)) = row else {
            return Ok(None);
        };

        if output.is_none() {
            return Ok(Some(
                bridge_core::task_store::NodeCheckpointOutput::TooLarge {
                    bytes: bytes as u64,
                },
            ));
        }

        let usage = usage_json
            .as_deref()
            .map(serde_json::from_str::<bridge_core::orch::UsageSnapshot>)
            .transpose()
            .map_err(|_| BridgeError::StoreFailure)?;

        Ok(Some(bridge_core::task_store::NodeCheckpointOutput::Found {
            output: output.unwrap(),
            ok: ok != 0,
            usage,
            bytes: bytes as u64,
        }))
    }

    async fn progress_snapshot(
        &self,
        task: &TaskId,
    ) -> Result<bridge_core::task_store::TaskProgressSnapshot, BridgeError> {
        use bridge_core::task_store::TaskProgressSnapshot;
        let conn = self.conn.lock().unwrap();
        // Use a transaction for a consistent read so cut_seq is exact.
        let tx = immediate_transaction(&conn)?;
        // Read task row: status, result, error, terminal_seq, last_event_seq.
        let (
            mut status_s,
            mut result,
            mut error,
            mut terminal_seq,
            mut cut_seq,
            terminal_projection_ready,
        ): (
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            i64,
        ) = tx
            .query_row(
                "SELECT status, result, error, terminal_seq, last_event_seq,
                        terminal_projection_ready FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        match terminal_projection_ready {
            1 => {}
            0 => {
                let seq = terminal_seq.ok_or(BridgeError::StoreFailure)?;
                status_s = bridge_core::task_store::TaskRecordStatus::Working
                    .as_str()
                    .to_owned();
                result = None;
                error = None;
                terminal_seq = None;
                cut_seq = seq.saturating_sub(1);
            }
            _ => return Err(BridgeError::StoreFailure),
        }
        let status = bridge_core::task_store::TaskRecordStatus::parse(&status_s)
            .ok_or(BridgeError::StoreFailure)?;
        // Read checkpoints ordered by seq (NULL seq → 0 via COALESCE).
        // Each stmt+rows pair is in its own scope so the borrow is released before the next prepare.
        let checkpoints: Vec<(NodeId, String, bool, i64)> = {
            let mut cp_stmt = tx
                .prepare(
                    "SELECT node_id, output, ok, COALESCE(seq, 0) FROM task_node_checkpoints
                     WHERE task_id=?1 ORDER BY COALESCE(seq, 0)",
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut cp_rows = cp_stmt
                .query(rusqlite::params![task.as_str()])
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut out = Vec::new();
            while let Some(row) = cp_rows.next().map_err(|_| BridgeError::StoreFailure)? {
                let node_s: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                let output: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
                let ok_i: i64 = row.get(2).map_err(|_| BridgeError::StoreFailure)?;
                let seq: i64 = row.get(3).map_err(|_| BridgeError::StoreFailure)?;
                let node = NodeId::parse(node_s).map_err(|_| BridgeError::StoreFailure)?;
                out.push((node, output, ok_i != 0, seq));
            }
            out
        };
        // Read in-progress start rows ordered by seq.
        let starts: Vec<(NodeId, i64)> = {
            let mut st_stmt = tx
                .prepare("SELECT node_id, seq FROM task_node_starts WHERE task_id=?1 ORDER BY seq")
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut st_rows = st_stmt
                .query(rusqlite::params![task.as_str()])
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut out = Vec::new();
            while let Some(row) = st_rows.next().map_err(|_| BridgeError::StoreFailure)? {
                let node_s: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                let seq: i64 = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
                let node = NodeId::parse(node_s).map_err(|_| BridgeError::StoreFailure)?;
                out.push((node, seq));
            }
            out
        };
        // Read-only transaction: commit or just let it drop — either is fine.
        drop(tx);
        Ok(TaskProgressSnapshot {
            status,
            result,
            error,
            checkpoints,
            starts,
            terminal_seq,
            cut_seq,
        })
    }
}

fn terminal_projection_boundary(
    conn: &rusqlite::Connection,
    task: &TaskId,
) -> Result<Option<i64>, BridgeError> {
    let (ready, terminal_seq): (i64, Option<i64>) = conn
        .query_row(
            "SELECT terminal_projection_ready, terminal_seq FROM tasks WHERE id=?1",
            rusqlite::params![task.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
    match ready {
        1 => Ok(None),
        0 => Ok(Some(terminal_seq.ok_or(BridgeError::StoreFailure)?)),
        _ => Err(BridgeError::StoreFailure),
    }
}

fn parse_workflow_durable_outcome(
    value: &str,
) -> Result<bridge_core::execution_policy::WorkflowDurableOutcomeV1, BridgeError> {
    use bridge_core::execution_policy::WorkflowDurableOutcomeV1;
    match value {
        "completed" => Ok(WorkflowDurableOutcomeV1::Completed),
        "completed_degraded" => Ok(WorkflowDurableOutcomeV1::CompletedDegraded),
        "failed" => Ok(WorkflowDurableOutcomeV1::Failed),
        "canceled" => Ok(WorkflowDurableOutcomeV1::Canceled),
        "interrupted" => Ok(WorkflowDurableOutcomeV1::Interrupted),
        _ => Err(BridgeError::StoreFailure),
    }
}

fn row_to_task(row: &rusqlite::Row) -> Result<bridge_core::task_store::TaskRecord, BridgeError> {
    use bridge_core::task_store::{TaskRecord, TaskRecordStatus};
    let id: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
    let workflow: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
    let status_s: String = row.get(2).map_err(|_| BridgeError::StoreFailure)?;
    let result: Option<String> = row.get(3).map_err(|_| BridgeError::StoreFailure)?;
    let error: Option<String> = row.get(4).map_err(|_| BridgeError::StoreFailure)?;
    let created_ms: i64 = row.get(5).map_err(|_| BridgeError::StoreFailure)?;
    let updated_ms: i64 = row.get(6).map_err(|_| BridgeError::StoreFailure)?;
    let last_artifact_ms: Option<i64> = row.get(7).map_err(|_| BridgeError::StoreFailure)?;
    let input: Option<String> = row.get(8).map_err(|_| BridgeError::StoreFailure)?;
    let workflow_spec_json: Option<String> = row.get(9).map_err(|_| BridgeError::StoreFailure)?;
    let resume_attempts: Option<i64> = row.get(10).map_err(|_| BridgeError::StoreFailure)?;
    let session_cwd: Option<String> = row.get(11).map_err(|_| BridgeError::StoreFailure)?;
    let batch_id: Option<String> = row.get(12).map_err(|_| BridgeError::StoreFailure)?;
    let item_id: Option<String> = row.get(13).map_err(|_| BridgeError::StoreFailure)?;
    let artifacts_purged_at: Option<i64> = row.get(14).map_err(|_| BridgeError::StoreFailure)?;
    Ok(TaskRecord {
        id: TaskId::parse(id).map_err(|_| BridgeError::StoreFailure)?,
        workflow,
        status: TaskRecordStatus::parse(&status_s).ok_or(BridgeError::StoreFailure)?,
        result,
        error,
        created_ms,
        updated_ms,
        last_artifact_ms,
        input: input.unwrap_or_default(),
        workflow_spec_json,
        resume_attempts: resume_attempts.unwrap_or(0) as u32,
        session_cwd,
        batch_id: batch_id
            .map(bridge_core::ids::BatchId::parse)
            .transpose()
            .map_err(|_| BridgeError::StoreFailure)?,
        item_id,
        artifacts_purged_at,
    })
}

fn project_task_record(
    mut task: bridge_core::task_store::TaskRecord,
    terminal_projection_ready: i64,
) -> Result<bridge_core::task_store::TaskRecord, BridgeError> {
    match terminal_projection_ready {
        1 => Ok(task),
        0 => {
            task.status = bridge_core::task_store::TaskRecordStatus::Working;
            task.result = None;
            task.error = None;
            Ok(task)
        }
        _ => Err(BridgeError::StoreFailure),
    }
}

fn row_to_pending_terminal_projection(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<bridge_core::task_store::PendingTerminalProjection, BridgeError>> {
    Ok((|| {
        let task = row_to_task(row)?;
        if !task.status.is_terminal() {
            return Err(BridgeError::StoreFailure);
        }
        let terminal_seq: Option<i64> = row.get(15).map_err(|_| BridgeError::StoreFailure)?;
        let attempt_id: Option<String> = row.get(16).map_err(|_| BridgeError::StoreFailure)?;
        let terminal_json: Option<String> = row.get(17).map_err(|_| BridgeError::StoreFailure)?;
        let attempt_id =
            bridge_core::ids::AttemptId::parse(attempt_id.ok_or(BridgeError::StoreFailure)?)
                .map_err(|_| BridgeError::StoreFailure)?;
        let terminal: bridge_core::workflow_history::AttemptTerminal =
            serde_json::from_str(terminal_json.as_deref().ok_or(BridgeError::StoreFailure)?)
                .map_err(|_| BridgeError::StoreFailure)?;
        terminal.validate().map_err(|_| BridgeError::StoreFailure)?;
        Ok(bridge_core::task_store::PendingTerminalProjection {
            task,
            attempt_id,
            terminal_seq: terminal_seq.ok_or(BridgeError::StoreFailure)?,
            terminal,
        })
    })())
}

fn row_to_batch(row: &rusqlite::Row) -> Result<bridge_core::task_store::BatchRecord, BridgeError> {
    use bridge_core::task_store::BatchRecord;
    let id: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
    let workflow: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
    let concurrency: i64 = row.get(2).map_err(|_| BridgeError::StoreFailure)?;
    let total: i64 = row.get(3).map_err(|_| BridgeError::StoreFailure)?;
    let status_s: String = row.get(4).map_err(|_| BridgeError::StoreFailure)?;
    let items_json: String = row.get(5).map_err(|_| BridgeError::StoreFailure)?;
    let error: Option<String> = row.get(6).map_err(|_| BridgeError::StoreFailure)?;
    let created_ms: i64 = row.get(7).map_err(|_| BridgeError::StoreFailure)?;
    let updated_ms: i64 = row.get(8).map_err(|_| BridgeError::StoreFailure)?;
    Ok(BatchRecord {
        id: bridge_core::ids::BatchId::parse(id).map_err(|_| BridgeError::StoreFailure)?,
        workflow,
        concurrency: concurrency as u32,
        total: total as u32,
        status: parse_batch_status(&status_s).ok_or(BridgeError::StoreFailure)?,
        items_json,
        error,
        created_ms,
        updated_ms,
    })
}

fn history_allocation_table_exists(
    conn: &rusqlite::Connection,
) -> Result<bool, SchemaMigrationError> {
    let objects = {
        let mut statement = conn.prepare(
            "SELECT type, name FROM sqlite_master
             WHERE type IN ('table','view')
               AND name COLLATE NOCASE='workflow_history_allocation'
             ORDER BY type, name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    match objects.as_slice() {
        [] => Ok(false),
        [(object_type, name)]
            if object_type == "table" && name == "workflow_history_allocation" =>
        {
            Ok(true)
        }
        _ => Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        )),
    }
}

fn sqlite_persisted_value_is_invalid(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::FromSqlConversionFailure(_, _, _)
            | rusqlite::Error::IntegralValueOutOfRange(_, _)
            | rusqlite::Error::InvalidColumnType(_, _, _)
    )
}

fn tagged_allocation_row_error(error: rusqlite::Error) -> SchemaMigrationError {
    if sqlite_persisted_value_is_invalid(&error) {
        SchemaMigrationError::Validation(MigrationValidationError::Corruption)
    } else {
        SchemaMigrationError::Sqlite(error)
    }
}

const CANONICAL_HISTORY_ALLOCATION_DDL: &str = "
    CREATE TABLE workflow_history_allocation (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        allocation_kind TEXT NOT NULL
            CHECK(allocation_kind IN ('configured','platform')),
        allocation_state TEXT NOT NULL
            CHECK(allocation_state IN ('migrating','ready')),
        accounting_version INTEGER NOT NULL CHECK(accounting_version=1),
        byte_limit INTEGER NOT NULL CHECK(byte_limit=134217728),
        slot_limit INTEGER NOT NULL CHECK(slot_limit=100000),
        summary_charge INTEGER NOT NULL CHECK(summary_charge=16384),
        attachment_charge INTEGER NOT NULL CHECK(attachment_charge=1024),
        charged_bytes INTEGER NOT NULL CHECK(charged_bytes>=0 AND charged_bytes<=byte_limit),
        slots_used INTEGER NOT NULL CHECK(slots_used>=0 AND slots_used<=slot_limit),
        terminal_rows INTEGER NOT NULL
            CHECK(terminal_rows>=0 AND terminal_rows<=slots_used),
        CHECK(
            (allocation_kind='configured'
             AND charged_bytes=slots_used*(summary_charge+attachment_charge))
            OR
            (allocation_kind='platform' AND charged_bytes=0
             AND slots_used=0 AND terminal_rows=0)
        )
    )";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SchemaSqlToken {
    Word(String),
    Number(String),
    Quoted(String),
    Symbol(String),
}

fn schema_sql_tokens(sql: &str) -> Option<Vec<SchemaSqlToken>> {
    let mut tokens = Vec::new();
    let mut characters = sql.chars().peekable();
    while let Some(character) = characters.next() {
        if character.is_ascii_whitespace() {
            continue;
        }
        if matches!(character, '\'' | '"') {
            let delimiter = character;
            let mut quoted = String::from(character);
            let mut closed = false;
            while let Some(character) = characters.next() {
                quoted.push(character);
                if character == delimiter {
                    if characters.peek() == Some(&delimiter) {
                        quoted.push(characters.next()?);
                    } else {
                        closed = true;
                        break;
                    }
                }
            }
            if !closed {
                return None;
            }
            tokens.push(SchemaSqlToken::Quoted(quoted));
            continue;
        }
        if character.is_ascii_alphabetic() || character == '_' {
            let mut word = String::from(character.to_ascii_lowercase());
            while let Some(next) = characters.peek() {
                if next.is_ascii_alphanumeric() || *next == '_' {
                    word.push(characters.next()?.to_ascii_lowercase());
                } else {
                    break;
                }
            }
            tokens.push(SchemaSqlToken::Word(word));
            continue;
        }
        if character.is_ascii_digit() {
            let mut number = String::from(character);
            while characters.peek().is_some_and(char::is_ascii_digit) {
                number.push(characters.next()?);
            }
            tokens.push(SchemaSqlToken::Number(number));
            continue;
        }

        let symbol = match character {
            '-' if characters.peek() == Some(&'-') => return None,
            '/' if characters.peek() == Some(&'*') => return None,
            '<' if characters.peek() == Some(&'=') || characters.peek() == Some(&'>') => {
                format!("{character}{}", characters.next()?)
            }
            '>' if characters.peek() == Some(&'=') => {
                format!("{character}{}", characters.next()?)
            }
            '!' if characters.peek() == Some(&'=') => {
                format!("{character}{}", characters.next()?)
            }
            '!' => return None,
            '=' if characters.peek() == Some(&'=') => {
                format!("{character}{}", characters.next()?)
            }
            '|' if characters.peek() == Some(&'|') => {
                format!("{character}{}", characters.next()?)
            }
            '|' => return None,
            '-' if characters.peek() == Some(&'>') => {
                let mut operator = format!("{character}{}", characters.next()?);
                if characters.peek() == Some(&'>') {
                    operator.push(characters.next()?);
                }
                operator
            }
            '(' | ')' | ',' | '.' | ';' | '=' | '<' | '>' | '+' | '-' | '*' | '/' | '%' => {
                String::from(character)
            }
            _ => return None,
        };
        tokens.push(SchemaSqlToken::Symbol(symbol));
    }
    Some(tokens)
}

#[derive(Debug, PartialEq, Eq)]
struct TableSqlFingerprint {
    clauses: Vec<Vec<SchemaSqlToken>>,
    suffix: Vec<SchemaSqlToken>,
}

fn table_sql_fingerprint(sql: &str) -> Option<TableSqlFingerprint> {
    let tokens = schema_sql_tokens(sql)?;
    let open = tokens
        .iter()
        .position(|token| token == &SchemaSqlToken::Symbol("(".into()))?;
    let mut clauses = Vec::new();
    let mut clause = Vec::new();
    let mut nested = 0usize;
    let mut close = None;
    for (offset, token) in tokens.iter().enumerate().skip(open + 1) {
        match token {
            SchemaSqlToken::Symbol(symbol) if symbol == "(" => {
                nested = nested.checked_add(1)?;
                clause.push(token.clone());
            }
            SchemaSqlToken::Symbol(symbol) if symbol == ")" => {
                if nested == 0 {
                    if !clause.is_empty() {
                        clauses.push(std::mem::take(&mut clause));
                    }
                    close = Some(offset);
                    break;
                }
                nested -= 1;
                clause.push(token.clone());
            }
            SchemaSqlToken::Symbol(symbol) if symbol == "," && nested == 0 => {
                if clause.is_empty() {
                    return None;
                }
                clauses.push(std::mem::take(&mut clause));
            }
            _ => clause.push(token.clone()),
        }
    }
    let close = close?;
    let suffix = tokens[(close + 1)..]
        .iter()
        .filter(|token| token != &&SchemaSqlToken::Symbol(";".into()))
        .cloned()
        .collect();
    Some(TableSqlFingerprint { clauses, suffix })
}

#[derive(Debug, PartialEq, Eq)]
enum SchemaObjectSqlFingerprint {
    Table(Option<TableSqlFingerprint>),
    Other(Option<Vec<SchemaSqlToken>>),
}

#[derive(Debug, PartialEq, Eq)]
struct SchemaObjectFingerprint {
    object_type: String,
    name: String,
    table: String,
    sql: SchemaObjectSqlFingerprint,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TableColumnFingerprint {
    cid: i64,
    name: String,
    declared_type: String,
    not_null: i64,
    default_value: Option<String>,
    primary_key_ordinal: i64,
    hidden: i64,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ForeignKeyFingerprint {
    id: i64,
    sequence: i64,
    parent_table: String,
    from_column: String,
    to_column: Option<String>,
    on_update: String,
    on_delete: String,
    match_kind: String,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IndexColumnReference {
    RowId,
    Expression,
    Column(String),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct IndexColumnFingerprint {
    sequence: i64,
    reference: IndexColumnReference,
    descending: i64,
    collation: String,
    key: i64,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct IndexFingerprint {
    name: String,
    unique: i64,
    origin: String,
    partial: i64,
    columns: Vec<IndexColumnFingerprint>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TableFingerprint {
    name: String,
    columns: Vec<TableColumnFingerprint>,
    foreign_keys: Vec<ForeignKeyFingerprint>,
    indexes: Vec<IndexFingerprint>,
}

#[derive(Debug, PartialEq, Eq)]
struct SqliteSchemaFingerprint {
    objects: Vec<SchemaObjectFingerprint>,
    tables: Vec<TableFingerprint>,
}

fn quote_schema_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn sqlite_schema_fingerprint(
    conn: &rusqlite::Connection,
) -> Result<SqliteSchemaFingerprint, SchemaMigrationError> {
    let objects = {
        let mut statement = conn.prepare(
            "SELECT type, name, tbl_name, sql
             FROM sqlite_master
             WHERE name NOT GLOB 'sqlite_*'
             ORDER BY type COLLATE BINARY, name COLLATE BINARY",
        )?;
        let rows = statement.query_map([], |row| {
            let object_type = row.get::<_, String>(0)?;
            let sql = row.get::<_, Option<String>>(3)?;
            let sql = if object_type == "table" {
                SchemaObjectSqlFingerprint::Table(sql.as_deref().and_then(table_sql_fingerprint))
            } else {
                SchemaObjectSqlFingerprint::Other(sql.as_deref().and_then(schema_sql_tokens))
            };
            Ok(SchemaObjectFingerprint {
                object_type,
                name: row.get(1)?,
                table: row.get(2)?,
                sql,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let table_names = objects
        .iter()
        .filter(|object| object.object_type == "table")
        .map(|object| object.name.clone())
        .collect::<Vec<_>>();
    let mut tables = Vec::with_capacity(table_names.len());
    for name in table_names {
        let quoted_table = quote_schema_identifier(&name);
        let mut columns = {
            let mut statement = conn.prepare(&format!("PRAGMA table_xinfo({quoted_table})"))?;
            let rows = statement.query_map([], |row| {
                Ok(TableColumnFingerprint {
                    cid: row.get(0)?,
                    name: row.get(1)?,
                    declared_type: row.get(2)?,
                    not_null: row.get(3)?,
                    default_value: row.get(4)?,
                    primary_key_ordinal: row.get(5)?,
                    hidden: row.get(6)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        columns.sort_by_key(|column| column.cid);
        let mut foreign_keys = {
            let mut statement =
                conn.prepare(&format!("PRAGMA foreign_key_list({quoted_table})"))?;
            let rows = statement.query_map([], |row| {
                Ok(ForeignKeyFingerprint {
                    id: row.get(0)?,
                    sequence: row.get(1)?,
                    parent_table: row.get(2)?,
                    from_column: row.get(3)?,
                    to_column: row.get(4)?,
                    on_update: row.get(5)?,
                    on_delete: row.get(6)?,
                    match_kind: row.get(7)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        foreign_keys.sort();
        let mut indexes = {
            let mut statement = conn.prepare(&format!("PRAGMA index_list({quoted_table})"))?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut index_fingerprints = Vec::with_capacity(indexes.len());
        for (index_name, unique, origin, partial) in indexes.drain(..) {
            let quoted_index = quote_schema_identifier(&index_name);
            let columns = {
                let mut statement = conn.prepare(&format!("PRAGMA index_xinfo({quoted_index})"))?;
                let rows = statement.query_map([], |row| {
                    let column_id = row.get::<_, i64>(1)?;
                    let column_name = row.get::<_, Option<String>>(2)?;
                    let reference = match column_id {
                        -1 => IndexColumnReference::RowId,
                        -2 => IndexColumnReference::Expression,
                        _ => IndexColumnReference::Column(
                            column_name.ok_or(rusqlite::Error::InvalidQuery)?,
                        ),
                    };
                    Ok(IndexColumnFingerprint {
                        sequence: row.get(0)?,
                        reference,
                        descending: row.get(3)?,
                        collation: row.get(4)?,
                        key: row.get(5)?,
                    })
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            index_fingerprints.push(IndexFingerprint {
                name: index_name,
                unique,
                origin,
                partial,
                columns,
            });
        }
        index_fingerprints.sort();
        tables.push(TableFingerprint {
            name,
            columns,
            foreign_keys,
            indexes: index_fingerprints,
        });
    }
    tables.sort();
    Ok(SqliteSchemaFingerprint { objects, tables })
}

const SERVED_V021_PRE_HISTORY_SCHEMA_DDL: &str = "
    CREATE TABLE sessions (
        task_id TEXT PRIMARY KEY,
        session_id TEXT,
        pending_request_id TEXT,
        pending_kind TEXT,
        created_at INTEGER NOT NULL DEFAULT 0,
        peer_task_id TEXT,
        cancel_requested INTEGER NOT NULL DEFAULT 0,
        fanout INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE tasks (
        id TEXT PRIMARY KEY,
        workflow TEXT NOT NULL,
        status TEXT NOT NULL,
        result TEXT,
        error TEXT,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL,
        last_artifact_ms INTEGER,
        artifacts_purged_at INTEGER,
        input TEXT NOT NULL DEFAULT '',
        workflow_spec_json TEXT,
        resume_attempts INTEGER NOT NULL DEFAULT 0,
        last_resume_ms INTEGER,
        session_cwd TEXT,
        last_event_seq INTEGER NOT NULL DEFAULT 0,
        terminal_seq INTEGER,
        journal_complete_from_birth INTEGER NOT NULL DEFAULT 0,
        batch_id TEXT,
        item_id TEXT
    );
    CREATE INDEX idx_tasks_updated ON tasks(updated_ms);
    CREATE UNIQUE INDEX idx_tasks_batch_item
        ON tasks(batch_id, item_id) WHERE batch_id IS NOT NULL;
    CREATE INDEX idx_tasks_artifact_retention
        ON tasks(status, updated_ms, last_artifact_ms);
    CREATE TABLE task_node_checkpoints (
        task_id TEXT NOT NULL,
        node_id TEXT NOT NULL,
        output TEXT NOT NULL,
        ok INTEGER NOT NULL,
        ts INTEGER NOT NULL,
        usage_json TEXT,
        seq INTEGER,
        PRIMARY KEY (task_id, node_id),
        FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
    );
    CREATE TABLE task_node_starts (
        task_id TEXT NOT NULL,
        node_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        ts INTEGER NOT NULL,
        PRIMARY KEY (task_id, node_id),
        FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
    );
    CREATE TABLE task_journal (
        task_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        event_json TEXT NOT NULL,
        PRIMARY KEY (task_id, seq),
        FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
    );
    CREATE TABLE turn_log (
        turn_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        task_id TEXT,
        workflow TEXT,
        node TEXT,
        attempt INTEGER NOT NULL,
        agent TEXT NOT NULL,
        model TEXT,
        effort TEXT,
        mode TEXT,
        prompt_id TEXT,
        started_ms INTEGER,
        completed_ms INTEGER,
        latency_ms INTEGER,
        ttft_ms INTEGER,
        outcome TEXT,
        failure_class TEXT,
        input_tokens INTEGER,
        output_tokens INTEGER,
        thought_tokens INTEGER,
        cached_read_tokens INTEGER,
        cached_write_tokens INTEGER,
        cost_amount REAL,
        cost_currency TEXT,
        traceparent TEXT,
        usage_finalized_ms INTEGER,
        usage_finalization_kind TEXT NOT NULL DEFAULT 'pending'
    );
    CREATE INDEX idx_turn_log_completed ON turn_log(completed_ms);
    CREATE INDEX idx_turn_log_task ON turn_log(task_id, node);
    CREATE INDEX idx_turn_log_eval ON turn_log(prompt_id, model, effort);
    CREATE INDEX idx_turn_log_retention
        ON turn_log(usage_finalized_ms, completed_ms);
    CREATE TABLE batch (
        id TEXT PRIMARY KEY,
        workflow TEXT NOT NULL,
        concurrency INTEGER NOT NULL,
        total INTEGER NOT NULL,
        status TEXT NOT NULL,
        items_json TEXT NOT NULL,
        error TEXT,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL
    );
    CREATE TABLE harvest_raw_records_v1 (
        audit_id TEXT PRIMARY KEY NOT NULL,
        task_id TEXT NOT NULL,
        run_id TEXT NOT NULL,
        node_id TEXT NOT NULL,
        attempt_id INTEGER NOT NULL
            CHECK (attempt_id >= 0 AND attempt_id <= 4294967295),
        turn_id TEXT NOT NULL,
        backend_id TEXT NOT NULL,
        producer_id TEXT NOT NULL,
        declared_capability_json TEXT NOT NULL,
        raw_body TEXT NOT NULL,
        raw_len_bytes INTEGER NOT NULL CHECK (raw_len_bytes >= 0),
        raw_body_sha256 BLOB NOT NULL CHECK (length(raw_body_sha256) = 32),
        prefix_attestation_json TEXT NOT NULL,
        provenance_sha256 BLOB NOT NULL CHECK (length(provenance_sha256) = 32),
        created_at_ms INTEGER NOT NULL,
        UNIQUE (run_id, node_id, attempt_id, turn_id)
    );
    CREATE TABLE harvest_sanitization_decisions_v1 (
        audit_id TEXT PRIMARY KEY NOT NULL,
        mode TEXT NOT NULL CHECK (mode IN ('off', 'attested_prefix_v1')),
        decision TEXT NOT NULL CHECK (decision IN (
            'kept_off',
            'kept_no_attestation',
            'kept_invalid_attestation',
            'kept_suspicious_attestation',
            'kept_zero_prefix',
            'cut_attested'
        )),
        reason TEXT,
        node_id TEXT NOT NULL,
        producer_id TEXT NOT NULL,
        issuer_id TEXT,
        raw_body_sha256 BLOB NOT NULL CHECK (length(raw_body_sha256) = 32),
        effective_body_sha256 BLOB NOT NULL CHECK (length(effective_body_sha256) = 32),
        raw_len_bytes INTEGER NOT NULL CHECK (raw_len_bytes >= 0),
        effective_len_bytes INTEGER NOT NULL CHECK (effective_len_bytes >= 0),
        cut_byte_offset INTEGER CHECK (cut_byte_offset >= 0),
        provenance_sha256 BLOB NOT NULL CHECK (length(provenance_sha256) = 32),
        suspicious_threshold_percent INTEGER NOT NULL
            CHECK (suspicious_threshold_percent = 90),
        created_at_ms INTEGER NOT NULL,
        FOREIGN KEY (audit_id) REFERENCES harvest_raw_records_v1(audit_id)
            ON DELETE CASCADE
    );
    CREATE INDEX harvest_raw_records_v1_task_idx
        ON harvest_raw_records_v1(task_id, created_at_ms, audit_id);
    CREATE INDEX harvest_raw_records_v1_attempt_idx
        ON harvest_raw_records_v1(run_id, node_id, attempt_id, turn_id);
";

const TAGGED_V021_PROFILE_DOWNGRADE_DDL: &str = "
    DROP INDEX idx_tasks_artifact_retention;
    DROP INDEX idx_turn_log_retention;
    DROP TABLE harvest_sanitization_decisions_v1;
    DROP TABLE harvest_raw_records_v1;
    ALTER TABLE tasks DROP COLUMN last_artifact_ms;
    ALTER TABLE tasks DROP COLUMN artifacts_purged_at;
    ALTER TABLE turn_log DROP COLUMN usage_finalized_ms;
    ALTER TABLE turn_log DROP COLUMN usage_finalization_kind;
";

#[derive(Clone, Copy)]
enum PreHistoryTaskStoreProfile {
    TaggedV021,
    ServedV021,
}

fn create_pre_history_task_store_profile(
    conn: &rusqlite::Connection,
    profile: PreHistoryTaskStoreProfile,
) -> Result<(), SchemaMigrationError> {
    conn.execute_batch(SERVED_V021_PRE_HISTORY_SCHEMA_DDL)?;
    if matches!(profile, PreHistoryTaskStoreProfile::TaggedV021) {
        conn.execute_batch(TAGGED_V021_PROFILE_DOWNGRADE_DDL)?;
    }
    Ok(())
}

fn pre_history_task_store_profile_fingerprint(
    profile: PreHistoryTaskStoreProfile,
) -> Result<SqliteSchemaFingerprint, SchemaMigrationError> {
    let expected = rusqlite::Connection::open_in_memory()?;
    create_pre_history_task_store_profile(&expected, profile)?;
    sqlite_schema_fingerprint(&expected)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryAccountingSchema {
    V1,
    V2,
}

fn validate_history_allocation_schema(
    conn: &rusqlite::Connection,
) -> Result<HistoryAccountingSchema, SchemaMigrationError> {
    let persisted: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type='table' AND name='workflow_history_allocation'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let persisted = persisted.as_deref().and_then(schema_sql_tokens);
    if persisted == schema_sql_tokens(CANONICAL_HISTORY_ALLOCATION_DDL) {
        return Ok(HistoryAccountingSchema::V1);
    }
    if persisted
        == schema_sql_tokens(crate::history_accounting::CANONICAL_HISTORY_ALLOCATION_V2_DDL)
    {
        return Ok(HistoryAccountingSchema::V2);
    }
    Err(SchemaMigrationError::Validation(
        MigrationValidationError::AllocationSchema,
    ))
}

fn validate_history_mutation_reserve_schema(
    conn: &rusqlite::Connection,
) -> Result<(), SchemaMigrationError> {
    let persisted: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type='table' AND name='workflow_history_mutation_reserve'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if persisted.as_deref().and_then(schema_sql_tokens)
        != schema_sql_tokens(crate::history_accounting::CANONICAL_HISTORY_MUTATION_RESERVE_DDL)
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }

    let indexes = {
        let mut statement = conn.prepare("PRAGMA index_list(workflow_history_mutation_reserve)")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if indexes.len() != 1 || indexes[0].1 != 1 || indexes[0].2 != "pk" || indexes[0].3 != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }
    let key_columns = {
        let mut statement = conn.prepare(&format!("PRAGMA index_xinfo('{}')", indexes[0].0))?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let keys = key_columns
        .into_iter()
        .filter(|(_, _, key)| *key == 1)
        .map(|(seq, name, _)| (seq, name))
        .collect::<Vec<_>>();
    if keys
        != vec![
            (0, Some("attempt_id".to_owned())),
            (1, Some("mutation_kind".to_owned())),
            (2, Some("ordinal".to_owned())),
        ]
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }
    let separately_rooted_indexes: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_schema
         WHERE type='index' AND tbl_name='workflow_history_mutation_reserve'",
        [],
        |row| row.get(0),
    )?;
    if separately_rooted_indexes != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryIdentityDispositionColumn {
    LegacySummaryAttached,
    HistoryDisposition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UntaggedHistorySchema {
    PreHistoryTaskStore,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WritableHistorySchemaAdmission {
    Tagged(HistoryAllocationKind),
    Untagged(UntaggedHistorySchema),
    Absent,
}

fn history_identity_disposition_column(
    conn: &rusqlite::Connection,
) -> Result<HistoryIdentityDispositionColumn, SchemaMigrationError> {
    let mut statement = conn.prepare("PRAGMA table_info(attempt_identities)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    match (
        columns.contains("history_disposition"),
        columns.contains("summary_attached"),
    ) {
        (true, false) => Ok(HistoryIdentityDispositionColumn::HistoryDisposition),
        (false, true) => Ok(HistoryIdentityDispositionColumn::LegacySummaryAttached),
        _ => Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        )),
    }
}

fn sqlite_table_columns(
    conn: &rusqlite::Connection,
    table: &str,
) -> Result<HashSet<String>, SchemaMigrationError> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(columns)
}

fn sqlite_columns_are(columns: &HashSet<String>, expected: &[&str]) -> bool {
    columns.len() == expected.len() && expected.iter().all(|name| columns.contains(*name))
}

fn validate_pre_history_task_store_schema(
    conn: &rusqlite::Connection,
) -> Result<(), SchemaMigrationError> {
    let corruption = || SchemaMigrationError::Validation(MigrationValidationError::Corruption);
    let actual = sqlite_schema_fingerprint(conn)?;
    let tagged =
        pre_history_task_store_profile_fingerprint(PreHistoryTaskStoreProfile::TaggedV021)?;
    let served =
        pre_history_task_store_profile_fingerprint(PreHistoryTaskStoreProfile::ServedV021)?;
    if actual != tagged && actual != served {
        return Err(corruption());
    }
    let user_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name NOT GLOB 'sqlite_*'",
        [],
        |row| row.get(0),
    )?;
    let batch_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='batch'",
        [],
        |row| row.get(0),
    )?;
    if batch_tables != 1 {
        return Err(corruption());
    }

    let sessions = sqlite_table_columns(conn, "sessions")?;
    let tasks = sqlite_table_columns(conn, "tasks")?;
    let checkpoints = sqlite_table_columns(conn, "task_node_checkpoints")?;
    let starts = sqlite_table_columns(conn, "task_node_starts")?;
    let journal = sqlite_table_columns(conn, "task_journal")?;
    let turns = sqlite_table_columns(conn, "turn_log")?;
    let batch = sqlite_table_columns(conn, "batch")?;

    if !sqlite_columns_are(
        &sessions,
        &[
            "task_id",
            "session_id",
            "pending_request_id",
            "pending_kind",
            "created_at",
            "peer_task_id",
            "cancel_requested",
            "fanout",
        ],
    ) || !sqlite_columns_are(
        &checkpoints,
        &[
            "task_id",
            "node_id",
            "output",
            "ok",
            "ts",
            "usage_json",
            "seq",
        ],
    ) || !sqlite_columns_are(&starts, &["task_id", "node_id", "seq", "ts"])
        || !sqlite_columns_are(&journal, &["task_id", "seq", "event_json"])
        || !sqlite_columns_are(
            &batch,
            &[
                "id",
                "workflow",
                "concurrency",
                "total",
                "status",
                "items_json",
                "error",
                "created_ms",
                "updated_ms",
            ],
        )
    {
        return Err(corruption());
    }

    const V021_TASK_COLUMNS: &[&str] = &[
        "id",
        "workflow",
        "status",
        "result",
        "error",
        "created_ms",
        "updated_ms",
        "input",
        "workflow_spec_json",
        "resume_attempts",
        "last_resume_ms",
        "session_cwd",
        "last_event_seq",
        "terminal_seq",
        "journal_complete_from_birth",
        "batch_id",
        "item_id",
    ];
    const SERVED_V021_TASK_COLUMNS: &[&str] = &[
        "id",
        "workflow",
        "status",
        "result",
        "error",
        "created_ms",
        "updated_ms",
        "last_artifact_ms",
        "artifacts_purged_at",
        "input",
        "workflow_spec_json",
        "resume_attempts",
        "last_resume_ms",
        "session_cwd",
        "last_event_seq",
        "terminal_seq",
        "journal_complete_from_birth",
        "batch_id",
        "item_id",
    ];
    const V021_TURN_COLUMNS: &[&str] = &[
        "turn_id",
        "session_id",
        "task_id",
        "workflow",
        "node",
        "attempt",
        "agent",
        "model",
        "effort",
        "mode",
        "prompt_id",
        "started_ms",
        "completed_ms",
        "latency_ms",
        "ttft_ms",
        "outcome",
        "failure_class",
        "input_tokens",
        "output_tokens",
        "thought_tokens",
        "cached_read_tokens",
        "cached_write_tokens",
        "cost_amount",
        "cost_currency",
        "traceparent",
    ];
    const SERVED_V021_TURN_COLUMNS: &[&str] = &[
        "turn_id",
        "session_id",
        "task_id",
        "workflow",
        "node",
        "attempt",
        "agent",
        "model",
        "effort",
        "mode",
        "prompt_id",
        "started_ms",
        "completed_ms",
        "latency_ms",
        "ttft_ms",
        "outcome",
        "failure_class",
        "input_tokens",
        "output_tokens",
        "thought_tokens",
        "cached_read_tokens",
        "cached_write_tokens",
        "cost_amount",
        "cost_currency",
        "traceparent",
        "usage_finalized_ms",
        "usage_finalization_kind",
    ];

    let harvest_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name IN (
             'harvest_raw_records_v1', 'harvest_sanitization_decisions_v1'
         )",
        [],
        |row| row.get(0),
    )?;
    let harvest_namespace_objects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type IN ('table','view') AND (
             name COLLATE NOCASE='harvest_raw_records_v1'
             OR name COLLATE NOCASE='harvest_sanitization_decisions_v1'
         )",
        [],
        |row| row.get(0),
    )?;

    let tagged_v021 = user_tables == 7
        && harvest_tables == 0
        && harvest_namespace_objects == 0
        && sqlite_columns_are(&tasks, V021_TASK_COLUMNS)
        && sqlite_columns_are(&turns, V021_TURN_COLUMNS);
    let served_v021 = user_tables == 9
        && harvest_tables == 2
        && harvest_namespace_objects == 2
        && sqlite_columns_are(&tasks, SERVED_V021_TASK_COLUMNS)
        && sqlite_columns_are(&turns, SERVED_V021_TURN_COLUMNS);
    if tagged_v021 {
        return Ok(());
    }
    if !served_v021 {
        return Err(corruption());
    }

    let raw_harvest = sqlite_table_columns(conn, "harvest_raw_records_v1")?;
    let sanitization = sqlite_table_columns(conn, "harvest_sanitization_decisions_v1")?;
    if !sqlite_columns_are(
        &raw_harvest,
        &[
            "audit_id",
            "task_id",
            "run_id",
            "node_id",
            "attempt_id",
            "turn_id",
            "backend_id",
            "producer_id",
            "declared_capability_json",
            "raw_body",
            "raw_len_bytes",
            "raw_body_sha256",
            "prefix_attestation_json",
            "provenance_sha256",
            "created_at_ms",
        ],
    ) || !sqlite_columns_are(
        &sanitization,
        &[
            "audit_id",
            "mode",
            "decision",
            "reason",
            "node_id",
            "producer_id",
            "issuer_id",
            "raw_body_sha256",
            "effective_body_sha256",
            "raw_len_bytes",
            "effective_len_bytes",
            "cut_byte_offset",
            "provenance_sha256",
            "suspicious_threshold_percent",
            "created_at_ms",
        ],
    ) {
        return Err(corruption());
    }
    Ok(())
}

fn validate_untagged_history_schema(
    conn: &rusqlite::Connection,
) -> Result<UntaggedHistorySchema, SchemaMigrationError> {
    if history_allocation_table_exists(conn)? {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationKind,
        ));
    }
    let task_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name IN (
             'sessions', 'tasks', 'task_node_checkpoints', 'task_node_starts',
             'task_journal', 'turn_log'
         )",
        [],
        |row| row.get(0),
    )?;
    if task_tables != 6 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let history_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name IN (
             'task_attempt_locators', 'attempt_identities',
             'workflow_attempt_summaries', 'workflow_history_rewrite_reserve'
         )",
        [],
        |row| row.get(0),
    )?;
    let attachments: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name='workflow_history_attachment'",
        [],
        |row| row.get(0),
    )?;

    if history_tables == 0 {
        let history_namespace_objects: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type IN ('table','view') AND (
                 name COLLATE NOCASE='task_attempt_locators'
                 OR name COLLATE NOCASE='attempt_identities'
                 OR name COLLATE NOCASE='task_attempt_identities'
                 OR name COLLATE NOCASE='workflow_attempt_summaries'
                 OR name COLLATE NOCASE='workflow_history_attachment'
                 OR name COLLATE NOCASE='workflow_history_rewrite_reserve'
             )",
            [],
            |row| row.get(0),
        )?;
        if history_namespace_objects == 0 {
            validate_pre_history_task_store_schema(conn)?;
            return Ok(UntaggedHistorySchema::PreHistoryTaskStore);
        }
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    if history_tables != 4 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    for projection in [
        "SELECT task_id, session_id FROM sessions LIMIT 0",
        "SELECT id, workflow, status, result, error, created_ms, updated_ms FROM tasks LIMIT 0",
        "SELECT task_id, node_id, output, ok, ts FROM task_node_checkpoints LIMIT 0",
        "SELECT task_id, node_id, seq, ts FROM task_node_starts LIMIT 0",
        "SELECT task_id, seq, event_json FROM task_journal LIMIT 0",
        "SELECT turn_id, session_id, attempt, agent FROM turn_log LIMIT 0",
    ] {
        conn.prepare(projection)?;
    }
    for projection in [
        "SELECT task_id, locator_json FROM task_attempt_locators LIMIT 0",
        "SELECT attempt_id, execution_id, ordinal, task_id, owner_surface
         FROM attempt_identities LIMIT 0",
        "SELECT attempt_id, execution_id, parent_attempt_id, ordinal, task_id,
                workflow, task_class, surface, policy, workload_fingerprint,
                started_ms, completed_ms, status, outcome, degraded, pinned,
                charged_bytes, reservation_json, terminal_json
         FROM workflow_attempt_summaries LIMIT 0",
        "SELECT singleton, reserve FROM workflow_history_rewrite_reserve LIMIT 0",
    ] {
        conn.prepare(projection)?;
    }
    history_identity_disposition_column(conn)?;
    if attachments == 1 {
        conn.prepare("SELECT attempt_id, charged_bytes FROM workflow_history_attachment LIMIT 0")?;
    }
    Ok(UntaggedHistorySchema::History)
}

fn validate_untagged_history_schema_path(
    path: &std::path::Path,
) -> Result<UntaggedHistorySchema, bridge_core::workflow_history::LedgerError> {
    let mut connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    let tx = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(|error| history_error(&error))?;
    let disposition =
        validate_untagged_history_schema(&tx).map_err(|error| schema_migration_error(&error))?;
    tx.commit().map_err(|error| history_error(&error))?;
    Ok(disposition)
}

fn accounting_validation_error(
    error: bridge_core::workflow_history::LedgerError,
) -> SchemaMigrationError {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    let kind = match error.reason {
        R::UnsupportedConfiguration => MigrationValidationError::UnsupportedConfiguration,
        R::CapacityProtected => MigrationValidationError::CapacityProtected,
        R::Corruption => MigrationValidationError::Corruption,
        _ => MigrationValidationError::AllocationSchema,
    };
    SchemaMigrationError::Validation(kind)
}

fn validate_v2_allocation_namespace(
    conn: &rusqlite::Connection,
) -> Result<(), SchemaMigrationError> {
    use crate::history_accounting::HISTORY_ALLOCATION_TABLES_V2;

    let names = HISTORY_ALLOCATION_TABLES_V2
        .iter()
        .copied()
        .collect::<HashSet<_>>();
    let is_reserved_history_name = |name: &str| {
        let name = name.to_ascii_lowercase();
        name.starts_with("workflow_history_") || name.starts_with("workflow_attempt_")
    };
    let is_history_root = |name: &str| {
        names
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(name))
    };
    let is_authority_root = |name: &str| {
        name.eq_ignore_ascii_case("attempt_identities")
            || name.eq_ignore_ascii_case("task_attempt_locators")
    };
    let objects = {
        let mut statement = conn.prepare(
            "SELECT type, name, tbl_name FROM sqlite_schema
             WHERE type IN ('table','index','trigger')
             ORDER BY type, name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (object_type, name, table) in objects {
        let invalid = match object_type.as_str() {
            "table" => is_reserved_history_name(&name) && !names.contains(name.as_str()),
            "index" => is_reserved_history_name(&name) && !names.contains(table.as_str()),
            // A trigger can dirty roots that are not visible from the top-level
            // statement; V2 admits none on history or its co-mutated authority.
            "trigger" => {
                is_reserved_history_name(&name)
                    || is_history_root(&table)
                    || is_authority_root(&table)
            }
            _ => true,
        };
        if invalid {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::AllocationSchema,
            ));
        }
    }
    let tables = {
        let mut statement =
            conn.prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for table in tables {
        if table.to_ascii_lowercase().starts_with("sqlite_") {
            continue;
        }
        let child_is_history = is_history_root(&table);
        let mut statement = conn.prepare("SELECT \"table\" FROM pragma_foreign_key_list(?1)")?;
        let rows = statement.query_map(rusqlite::params![table], |row| row.get::<_, String>(0))?;
        for target in rows {
            let target = target?;
            if child_is_history != is_history_root(&target) {
                return Err(SchemaMigrationError::Validation(
                    MigrationValidationError::AllocationSchema,
                ));
            }
        }
    }
    Ok(())
}

fn validate_v2_ticket_roster(
    conn: &rusqlite::Connection,
    tickets: &[crate::history_accounting::MutationTicketV2],
    current_reserve: u64,
) -> Result<(), SchemaMigrationError> {
    use crate::history_accounting::{
        MutationKindV2 as Kind, MAINTENANCE_TICKET_OWNER, OPERATOR_TICKET_OWNER,
        TICKET_STATE_RESERVED,
    };
    use bridge_core::execution_policy::{FanOutPolicyV1, FrozenWorkflowControlsV1};
    use bridge_core::workflow_history::{
        WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
    };

    let corruption = || SchemaMigrationError::Validation(MigrationValidationError::Corruption);
    let summaries = {
        let mut statement = conn.prepare(
            "SELECT attempt_id, evidence_schema_version, status,
                    reservation_json, structured_reservation_json, controls_json, controls_fingerprint
             FROM workflow_attempt_summaries ORDER BY attempt_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut expected = HashMap::<String, HashSet<(i64, u32)>>::new();
    for (
        attempt_id,
        evidence_schema_version,
        _status,
        reservation_json,
        structured_json,
        controls_json,
        controls_fingerprint,
    ) in summaries
    {
        let Some(reservation_json) = reservation_json else {
            if evidence_schema_version != 0
                || structured_json.is_some()
                || controls_json.is_some()
                || controls_fingerprint.is_some()
            {
                return Err(corruption());
            }
            continue;
        };
        match evidence_schema_version {
            0 => {
                if structured_json.is_some()
                    || controls_json.is_some()
                    || controls_fingerprint.is_some()
                {
                    return Err(corruption());
                }
                let reservation: bridge_core::workflow_history::AttemptReservation =
                    serde_json::from_str(&reservation_json).map_err(|_| corruption())?;
                reservation.validate().map_err(|_| corruption())?;
                if serde_json::to_string(&reservation).map_err(|_| corruption())?
                    != reservation_json
                    || reservation.identity.attempt_id.as_str() != attempt_id
                {
                    return Err(corruption());
                }
                // Migrated schema-0 rows predate structured mutation tickets.
                // Their absence is intentional, so they contribute no roster.
            }
            value if value == i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1) => {
                let structured_json = structured_json.ok_or_else(corruption)?;
                let reservation: bridge_core::workflow_history::AttemptReservationV2 =
                    serde_json::from_str(&structured_json).map_err(|_| corruption())?;
                reservation.validate().map_err(|_| corruption())?;
                let canonical_structured =
                    serde_json::to_string(&reservation).map_err(|_| corruption())?;
                if canonical_structured != structured_json
                    || serde_json::to_string(&reservation.reservation).map_err(|_| corruption())?
                        != reservation_json
                    || reservation.reservation.identity.attempt_id.as_str() != attempt_id
                    || controls_json.as_deref() != Some(reservation.controls_json.as_str())
                    || controls_fingerprint.as_deref()
                        != Some(reservation.controls_fingerprint.as_str())
                {
                    return Err(corruption());
                }
                let controls: FrozenWorkflowControlsV1 =
                    serde_json::from_str(controls_json.as_deref().ok_or_else(corruption)?)
                        .map_err(|_| corruption())?;
                let roster = expected.entry(attempt_id).or_default();
                for kind in [
                    Kind::Admission,
                    Kind::PromptAcceptance,
                    Kind::AttemptTerminal,
                    Kind::CleanupSettlement,
                    Kind::FinalActivity,
                    Kind::BootReconciliation,
                ] {
                    roster.insert((kind.code(), 0));
                }
                if !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent) {
                    roster.insert((Kind::TriggerBarrier.code(), 0));
                }
                for node in reservation.nodes {
                    roster.insert((Kind::NodeTerminal.code(), node.sorted_ordinal));
                }
            }
            value if value == i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3) => {
                let structured_json = structured_json.ok_or_else(corruption)?;
                let reservation: bridge_core::workflow_history::AttemptReservationV3 =
                    serde_json::from_str(&structured_json).map_err(|_| corruption())?;
                reservation.validate().map_err(|_| corruption())?;
                if serde_json::to_string(&reservation).map_err(|_| corruption())? != structured_json
                    || serde_json::to_string(&reservation.reservation).map_err(|_| corruption())?
                        != reservation_json
                    || controls_json.as_deref() != Some(reservation.controls_json.as_str())
                    || controls_fingerprint.as_deref()
                        != Some(reservation.controls_fingerprint.as_str())
                    || reservation.reservation.identity.attempt_id.as_str() != attempt_id
                {
                    return Err(corruption());
                }
                let controls: FrozenWorkflowControlsV1 =
                    serde_json::from_str(&reservation.controls_json).map_err(|_| corruption())?;
                let roster = expected.entry(attempt_id).or_default();
                for kind in [
                    Kind::Admission,
                    Kind::PromptAcceptance,
                    Kind::AttemptTerminal,
                    Kind::FinalActivity,
                    Kind::BootReconciliation,
                ] {
                    roster.insert((kind.code(), 0));
                }
                if !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent) {
                    roster.insert((Kind::TriggerBarrier.code(), 0));
                }
                for node in reservation.nodes {
                    roster.insert((Kind::NodeTerminal.code(), node.sorted_ordinal));
                    roster.insert((Kind::CleanupSettlement.code(), node.sorted_ordinal));
                }
            }
            _ => return Err(corruption()),
        }
    }

    let mut actual = HashMap::<String, HashSet<(i64, u32)>>::new();
    for ticket in tickets {
        if ticket.attempt_id == MAINTENANCE_TICKET_OWNER {
            if ticket.kind != Kind::Retention
                || (ticket.state == TICKET_STATE_RESERVED && ticket.reserve != current_reserve)
            {
                return Err(corruption());
            }
            continue;
        }
        if ticket.attempt_id == OPERATOR_TICKET_OWNER {
            if ticket.state == TICKET_STATE_RESERVED {
                return Err(corruption());
            }
            continue;
        }
        bridge_core::ids::AttemptId::parse(ticket.attempt_id.clone()).map_err(|_| corruption())?;
        if ticket.state == TICKET_STATE_RESERVED && ticket.reserve != current_reserve {
            return Err(corruption());
        }
        actual
            .entry(ticket.attempt_id.clone())
            .or_default()
            .insert((ticket.kind.code(), ticket.ordinal));
    }
    if actual != expected {
        return Err(corruption());
    }
    Ok(())
}

fn validate_tagged_history_allocation_v2(
    conn: &rusqlite::Connection,
    expected_kind: HistoryAllocationKind,
    allow_platform_migrating: bool,
) -> Result<(), SchemaMigrationError> {
    use crate::history_accounting as accounting;

    accounting::validate_auto_vacuum(conn).map_err(accounting_validation_error)?;
    accounting::validate_only_main_writable_database(conn).map_err(accounting_validation_error)?;
    let regime = accounting::journal_regime(conn).map_err(accounting_validation_error)?;
    validate_v2_allocation_namespace(conn)?;
    let allocation = accounting::read_allocation_v2(conn)
        .map_err(accounting_validation_error)?
        .ok_or(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ))?;
    allocation
        .validate_shape(regime)
        .map_err(accounting_validation_error)?;
    let actual_kind = match allocation.allocation_kind {
        accounting::ALLOCATION_KIND_CONFIGURED => HistoryAllocationKind::Configured,
        accounting::ALLOCATION_KIND_PLATFORM => HistoryAllocationKind::Platform,
        _ => {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
    };
    let state_is_valid = allocation.allocation_state == accounting::ALLOCATION_STATE_READY
        || (actual_kind == HistoryAllocationKind::Platform
            && allow_platform_migrating
            && allocation.allocation_state == accounting::ALLOCATION_STATE_MIGRATING);
    if actual_kind != expected_kind || !state_is_valid {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationKind,
        ));
    }

    let (summaries, attachments, terminals, invalid_statuses): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT
             (SELECT COUNT(*) FROM workflow_attempt_summaries),
             (SELECT COUNT(*) FROM workflow_history_attachment),
             (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='terminal'),
             (SELECT COUNT(*) FROM workflow_attempt_summaries
              WHERE status NOT IN ('active','terminal'))",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    if summaries < 0
        || attachments != summaries
        || terminals < 0
        || terminals > summaries
        || invalid_statuses != 0
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let bad_rows: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM workflow_attempt_summaries summary
         LEFT JOIN workflow_history_attachment attachment
           ON attachment.attempt_id=summary.attempt_id
         LEFT JOIN attempt_identities identity
           ON identity.attempt_id=summary.attempt_id
         WHERE attachment.attempt_id IS NULL OR attachment.charged_bytes<>1024
            OR identity.attempt_id IS NULL OR identity.history_disposition<>1",
        [],
        |row| row.get(0),
    )?;
    if bad_rows != 0
        || allocation.slots_used
            != u64::try_from(summaries).map_err(|_| {
                SchemaMigrationError::Validation(MigrationValidationError::Corruption)
            })?
        || allocation.terminal_rows
            != u64::try_from(terminals).map_err(|_| {
                SchemaMigrationError::Validation(MigrationValidationError::Corruption)
            })?
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }

    let measured = accounting::measure_history_pages(conn).map_err(accounting_validation_error)?;
    let current_reserve =
        accounting::future_mutation_reserve(regime, measured.pages, measured.page_size)
            .map_err(accounting_validation_error)?;
    let tickets = accounting::read_mutation_tickets(conn).map_err(accounting_validation_error)?;
    validate_v2_ticket_roster(conn, &tickets, current_reserve)?;
    let components =
        accounting::ticket_components(regime, &tickets).map_err(accounting_validation_error)?;
    if allocation.history_page_bytes != measured.bytes
        || allocation.future_wal_reserve_bytes != components.future_wal_reserve_bytes
        || allocation.wal_debt_bytes != components.wal_debt_bytes
        || allocation.maintenance_reserve_bytes != components.maintenance_reserve_bytes
        || allocation.transient_journal_reserve_bytes != components.transient_journal_reserve_bytes
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    Ok(())
}

fn validate_tagged_history_allocation(
    conn: &rusqlite::Connection,
    expected_kind: HistoryAllocationKind,
    allow_platform_migrating: bool,
) -> Result<(), SchemaMigrationError> {
    use bridge_core::workflow_history::{
        CONFIGURED_SLOT_CHARGE, HISTORY_ATTACHMENT_CHARGE, MAX_CHARGED_BYTES, MAX_TERMINAL_ROWS,
        RETAINED_SUMMARY_CHARGE,
    };

    if !history_allocation_table_exists(conn)? {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let accounting_schema = validate_history_allocation_schema(conn)?;
    let mutation_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name='workflow_history_mutation_reserve'",
        [],
        |row| row.get(0),
    )?;
    if mutation_tables == 1 {
        validate_history_mutation_reserve_schema(conn)?;
    } else if mutation_tables != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }
    if accounting_schema == HistoryAccountingSchema::V2 {
        if mutation_tables != 1 {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::AllocationSchema,
            ));
        }
        return validate_tagged_history_allocation_v2(
            conn,
            expected_kind,
            allow_platform_migrating,
        );
    }
    let allocation_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM workflow_history_allocation",
        [],
        |row| row.get(0),
    )?;
    if allocation_rows != 1 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let row: Option<HistoryAllocationRow> = conn
        .query_row(
            "SELECT allocation_kind, allocation_state, accounting_version,
                    byte_limit, slot_limit, summary_charge, attachment_charge,
                    charged_bytes, slots_used, terminal_rows
             FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            },
        )
        .optional()
        .map_err(tagged_allocation_row_error)?;
    let Some((
        kind,
        state,
        version,
        byte_limit,
        slot_limit,
        summary_charge,
        attachment_charge,
        charged_bytes,
        slots_used,
        terminal_rows,
    )) = row
    else {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    };
    let actual_kind = HistoryAllocationKind::parse(&kind).ok_or(
        SchemaMigrationError::Validation(MigrationValidationError::Corruption),
    )?;
    if !matches!(state.as_str(), "migrating" | "ready") {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    if version != 1
        || byte_limit != i64::try_from(MAX_CHARGED_BYTES).unwrap_or(i64::MAX)
        || slot_limit != i64::try_from(MAX_TERMINAL_ROWS).unwrap_or(i64::MAX)
        || summary_charge != i64::try_from(RETAINED_SUMMARY_CHARGE).unwrap_or(i64::MAX)
        || attachment_charge != i64::try_from(HISTORY_ATTACHMENT_CHARGE).unwrap_or(i64::MAX)
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    if charged_bytes < 0
        || charged_bytes > i64::try_from(MAX_CHARGED_BYTES).unwrap_or(i64::MAX)
        || slots_used < 0
        || slots_used > i64::try_from(MAX_TERMINAL_ROWS).unwrap_or(i64::MAX)
        || terminal_rows < 0
        || terminal_rows > slots_used
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }

    #[cfg(test)]
    tagged_validation_after_metadata();

    let required_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name IN (
             'workflow_attempt_summaries',
             'workflow_history_attachment',
             'attempt_identities',
             'task_attempt_locators'
         )",
        [],
        |row| row.get(0),
    )?;
    if required_tables != 4 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let locators = {
        let mut statement = conn
            .prepare("SELECT task_id, locator_json FROM task_attempt_locators ORDER BY task_id")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (task_id, json) in locators {
        let locator: bridge_core::task_store::TaskAttemptLocator = serde_json::from_str(&json)
            .map_err(|_| SchemaMigrationError::Validation(MigrationValidationError::Corruption))?;
        if locator.identity.execution_id.as_str() != task_id {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
        let identity: Option<AttemptIdentityAuthorityRow> = conn
            .query_row(
                "SELECT execution_id, ordinal, task_id, owner_surface,
                        history_disposition, history_unavailable_reason
                 FROM attempt_identities WHERE attempt_id=?1",
                rusqlite::params![locator.identity.attempt_id.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((execution, ordinal, identity_task, surface, disposition, reason)) = identity
        else {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        };
        let marker = locator
            .telemetry_unavailable
            .map(|unavailable| unavailable.as_str());
        let disposition_coherent = match disposition {
            0 => reason.is_none() && marker.is_none(),
            1 => reason.is_none(),
            2 => reason.as_deref() == marker && marker.is_some(),
            _ => false,
        };
        if execution != locator.identity.execution_id.as_str()
            || ordinal != i64::from(locator.identity.ordinal)
            || identity_task.as_deref() != Some(task_id.as_str())
            || surface != "served_task"
            || !disposition_coherent
        {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
    }
    let structural_corruption: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM workflow_attempt_summaries summary
         LEFT JOIN workflow_history_attachment attachment
           ON attachment.attempt_id=summary.attempt_id
         LEFT JOIN attempt_identities identity
           ON identity.attempt_id=summary.attempt_id
         WHERE summary.status NOT IN ('active','terminal')
            OR attachment.attempt_id IS NULL
            OR attachment.charged_bytes<>1024
            OR identity.attempt_id IS NULL
            OR identity.history_disposition<>1",
        [],
        |row| row.get(0),
    )?;
    let orphan_attachments: i64 = conn.query_row(
        "SELECT COUNT(*) FROM workflow_history_attachment attachment
         LEFT JOIN workflow_attempt_summaries summary
           ON summary.attempt_id=attachment.attempt_id
         WHERE summary.attempt_id IS NULL",
        [],
        |row| row.get(0),
    )?;
    if structural_corruption != 0 || orphan_attachments != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }

    if actual_kind == HistoryAllocationKind::Platform {
        if charged_bytes != 0 || slots_used != 0 || terminal_rows != 0 {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
    } else {
        let (summaries, attachments, terminals, invalid_statuses): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                 (SELECT COUNT(*) FROM workflow_attempt_summaries),
                 (SELECT COUNT(*) FROM workflow_history_attachment),
                 (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='terminal'),
                 (SELECT COUNT(*) FROM workflow_attempt_summaries
                  WHERE status NOT IN ('active','terminal'))",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let bad_summaries: i64 = conn.query_row(
            "SELECT COUNT(*)
         FROM workflow_attempt_summaries summary
         LEFT JOIN workflow_history_attachment attachment
           ON attachment.attempt_id=summary.attempt_id
         LEFT JOIN attempt_identities identity
           ON identity.attempt_id=summary.attempt_id
         WHERE summary.charged_bytes<>16384
            OR attachment.attempt_id IS NULL
            OR attachment.charged_bytes<>1024
            OR identity.attempt_id IS NULL
            OR identity.history_disposition<>1",
            [],
            |row| row.get(0),
        )?;
        let orphan_attachments: i64 = conn.query_row(
            "SELECT COUNT(*)
         FROM workflow_history_attachment attachment
         LEFT JOIN workflow_attempt_summaries summary
           ON summary.attempt_id=attachment.attempt_id
         WHERE summary.attempt_id IS NULL",
            [],
            |row| row.get(0),
        )?;
        let expected_charge =
            summaries.checked_mul(i64::try_from(CONFIGURED_SLOT_CHARGE).unwrap_or(i64::MAX));
        if summaries < 0
            || attachments != summaries
            || terminals < 0
            || terminals > summaries
            || invalid_statuses != 0
            || bad_summaries != 0
            || orphan_attachments != 0
            || slots_used != summaries
            || terminal_rows != terminals
            || expected_charge != Some(charged_bytes)
        {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
    }

    let valid_state = state == "ready"
        || (actual_kind == HistoryAllocationKind::Platform
            && allow_platform_migrating
            && state == "migrating");
    if actual_kind != expected_kind || !valid_state {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationKind,
        ));
    }
    Ok(())
}

fn validate_history_allocation_path(
    path: &std::path::Path,
    expected_kind: HistoryAllocationKind,
    allow_platform_migrating: bool,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    let mut connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    let tx = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(|error| history_error(&error))?;
    validate_tagged_history_allocation(&tx, expected_kind, allow_platform_migrating)
        .map_err(|error| schema_migration_error(&error))?;
    tx.commit().map_err(|error| history_error(&error))?;
    Ok(())
}

fn prevalidate_tagged_history_path(
    path: &std::path::Path,
    expected_kind: Option<HistoryAllocationKind>,
    allow_platform_migrating: bool,
) -> Result<Option<HistoryAllocationKind>, bridge_core::workflow_history::LedgerError> {
    let database_exists = preflight_history_path(path)?;
    if !database_exists {
        return Ok(None);
    }
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    history_prevalidation_pause(path)?;
    let canonical_path = canonical_history_path(path)?;
    if expected_kind == Some(HistoryAllocationKind::Configured)
        && !prevalidate_configured_history_modes(&canonical_path)?
    {
        return Ok(None);
    }
    let Some(actual_kind) = probe_history_allocation_kind(&canonical_path)? else {
        return Ok(None);
    };
    if actual_kind == HistoryAllocationKind::Configured
        && expected_kind != Some(HistoryAllocationKind::Configured)
        && !prevalidate_configured_history_modes(&canonical_path)?
    {
        return Ok(None);
    }
    validate_history_allocation_path(
        &canonical_path,
        actual_kind,
        allow_platform_migrating && actual_kind == HistoryAllocationKind::Platform,
    )?;
    if expected_kind.is_some_and(|expected| expected != actual_kind) {
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Migration,
        ));
    }
    Ok(Some(actual_kind))
}

fn prevalidate_configured_history_modes(
    path: &std::path::Path,
) -> Result<bool, bridge_core::workflow_history::LedgerError> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(history_io_error_with_permission(
                &error,
                bridge_core::workflow_history::LedgerUnavailableReason::Open,
                bridge_core::workflow_history::LedgerUnavailableReason::Permission,
            ));
        }
    };
    if metadata.len() == 0 {
        return Ok(true);
    }
    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    crate::history_accounting::validate_auto_vacuum(&connection)?;
    // The journal mode is part of the configured proof too. Reading it through
    // the no-create connection cannot transition modes or create business rows.
    crate::history_accounting::journal_regime(&connection)?;
    crate::history_accounting::validate_only_main_writable_database(&connection)?;
    Ok(true)
}

fn probe_history_allocation_kind_snapshot(
    connection: &rusqlite::Connection,
) -> Result<Option<HistoryAllocationKind>, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let table_exists = history_allocation_table_exists(connection)
        .map_err(|error| schema_migration_error(&error))?;
    if !table_exists {
        return Ok(None);
    }
    let accounting_schema = validate_history_allocation_schema(connection)
        .map_err(|error| schema_migration_error(&error))?;
    let allocation_rows: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM workflow_history_allocation",
            [],
            |row| row.get(0),
        )
        .map_err(|error| history_migration_error(&error))?;
    if allocation_rows != 1 {
        return Err(LedgerError::new(R::Corruption));
    }
    match accounting_schema {
        HistoryAccountingSchema::V1 => {
            let persisted: Option<(String, String)> = connection
                .query_row(
                    "SELECT allocation_kind, allocation_state
                     FROM workflow_history_allocation WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| {
                    if sqlite_persisted_value_is_invalid(&error) {
                        LedgerError::new(R::Corruption)
                    } else {
                        history_migration_error(&error)
                    }
                })?;
            let Some((kind, state)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if !matches!(state.as_str(), "migrating" | "ready") {
                return Err(LedgerError::new(R::Corruption));
            }
            HistoryAllocationKind::parse(&kind)
                .map(Some)
                .ok_or_else(|| LedgerError::new(R::Corruption))
        }
        HistoryAccountingSchema::V2 => {
            let persisted: Option<(i64, i64)> = connection
                .query_row(
                    "SELECT allocation_kind, allocation_state
                     FROM workflow_history_allocation WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_attempt_read_error(&error))?;
            let Some((kind, state)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if !matches!(
                state,
                crate::history_accounting::ALLOCATION_STATE_MIGRATING
                    | crate::history_accounting::ALLOCATION_STATE_READY
            ) {
                return Err(LedgerError::new(R::Corruption));
            }
            match kind {
                crate::history_accounting::ALLOCATION_KIND_CONFIGURED => {
                    Ok(Some(HistoryAllocationKind::Configured))
                }
                crate::history_accounting::ALLOCATION_KIND_PLATFORM => {
                    Ok(Some(HistoryAllocationKind::Platform))
                }
                _ => Err(LedgerError::new(R::Corruption)),
            }
        }
    }
}

fn probe_history_allocation_kind(
    path: &std::path::Path,
) -> Result<Option<HistoryAllocationKind>, bridge_core::workflow_history::LedgerError> {
    let database_exists = preflight_history_path(path)?;
    if !database_exists {
        return Ok(None);
    }
    let mut connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    let tx = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(|error| history_error(&error))?;
    let kind = probe_history_allocation_kind_snapshot(&tx)?;
    tx.commit().map_err(|error| history_error(&error))?;
    Ok(kind)
}

#[cfg(test)]
fn history_schema_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    std::path::PathBuf::from(name)
}

#[cfg(test)]
fn history_kind_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".schema.lock");
    std::path::PathBuf::from(name)
}

#[cfg(test)]
fn history_admission_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".admission.lock");
    std::path::PathBuf::from(name)
}

fn history_attempt_lock_dir(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".attempt-locks");
    std::path::PathBuf::from(name)
}

fn ensure_history_write_supported() -> Result<(), bridge_core::workflow_history::LedgerError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }
}

fn bootstrap_selected_platform_history(
    path: &std::path::Path,
) -> Result<PlatformHistoryBootstrap, bridge_core::workflow_history::LedgerError> {
    ensure_history_write_supported()?;
    // This complete read-only validation is deliberately before the first
    // namespace mutation. An absent database and parent return None.
    prevalidate_tagged_history_path(path, Some(HistoryAllocationKind::Platform), true).map_err(
        |error| {
            if error.reason == bridge_core::workflow_history::LedgerUnavailableReason::Permission
                && error.sqlite_primary_code.is_none()
                && error.sqlite_extended_code.is_none()
            {
                bridge_core::workflow_history::LedgerError::new(
                    bridge_core::workflow_history::LedgerUnavailableReason::ReadOnlyParent,
                )
            } else {
                error
            }
        },
    )?;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        bootstrap_platform_history_root(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_bootstrap_error(
    error: &std::io::Error,
    namespace_error: bool,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    if error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(libc::EPERM | libc::EROFS))
    {
        LedgerError::new(R::ReadOnlyParent)
    } else if namespace_error
        && matches!(
            error.raw_os_error(),
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
        )
    {
        LedgerError::new(R::Open)
    } else {
        LedgerError::new(R::Io)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_directory_identity(
    directory: &std::fs::File,
) -> Result<(u64, u64, u32), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::unix::fs::MetadataExt as _;

    let metadata = directory
        .metadata()
        .map_err(|error| platform_bootstrap_error(&error, false))?;
    if !metadata.is_dir() {
        return Err(LedgerError::new(R::Open));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(LedgerError::new(R::ReadOnlyParent));
    }
    Ok((metadata.dev(), metadata.ino(), metadata.mode() & 0o777))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_platform_directory(
    path: &std::path::Path,
) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options
        .open(path)
        .map_err(|error| platform_bootstrap_error(&error, true))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)]
fn platform_suffix_observation(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
) -> Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError> {
    use std::os::fd::AsRawFd as _;

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(platform_bootstrap_error(
            &std::io::Error::last_os_error(),
            true,
        ));
    }
    let stat = unsafe { stat.assume_init() };
    Ok((
        stat.st_dev as u64,
        stat.st_ino as u64,
        stat.st_uid as u32,
        stat.st_mode as u32 & libc::S_IFMT as u32,
        stat.st_mode as u32 & 0o777,
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_suffix_entry(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
) -> Result<(u64, u64, u32, u32), bridge_core::workflow_history::LedgerError> {
    let (device, inode, uid, file_type, mode) = platform_suffix_observation(directory, name)?;
    if file_type != PLATFORM_DIRECTORY_FILE_TYPE {
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ));
    }
    if uid != unsafe { libc::geteuid() } {
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::ReadOnlyParent,
        ));
    }
    Ok((device, inode, uid, mode))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)]
fn platform_retained_suffix_observation(
    directory: &std::fs::File,
) -> Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = directory
        .metadata()
        .map_err(|error| platform_bootstrap_error(&error, false))?;
    Ok((
        metadata.dev(),
        metadata.ino(),
        metadata.uid(),
        metadata.mode() & libc::S_IFMT as u32,
        metadata.mode() & 0o777,
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_handoff_observation_matches(
    observation: PlatformSuffixObservation,
    expected_identity: (u64, u64),
    require_exact_0700: bool,
) -> bool {
    let (device, inode, uid, file_type, mode) = observation;
    file_type == PLATFORM_DIRECTORY_FILE_TYPE
        && uid == unsafe { libc::geteuid() }
        && (device, inode) == expected_identity
        && (!require_exact_0700 || mode == 0o700)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_handoff_retained_directory_observation(
    directory: &std::fs::File,
    expected_identity: (u64, u64),
    require_exact_0700: bool,
) -> Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let observation = platform_retained_suffix_observation(directory)?;
    if !platform_handoff_observation_matches(observation, expected_identity, require_exact_0700) {
        return Err(LedgerError::new(R::Open));
    }
    Ok(observation)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_handoff_child_observation_error(
    child_error: bridge_core::workflow_history::LedgerError,
    current_observation: Result<
        PlatformSuffixObservation,
        bridge_core::workflow_history::LedgerError,
    >,
    current_identity: (u64, u64),
    current_requires_exact_0700: bool,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    match current_observation {
        Ok(observation)
            if platform_handoff_observation_matches(
                observation,
                current_identity,
                current_requires_exact_0700,
            ) =>
        {
            child_error
        }
        Ok(_) => LedgerError::new(R::Open),
        Err(error) => error,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_handoff_child_observation(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
    current_identity: (u64, u64),
    current_requires_exact_0700: bool,
    child_identity: (u64, u64),
    child_requires_exact_0700: bool,
) -> Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    match platform_suffix_observation(directory, name) {
        Ok(observation)
            if platform_handoff_observation_matches(
                observation,
                child_identity,
                child_requires_exact_0700,
            ) =>
        {
            Ok(observation)
        }
        Ok(_) => Err(LedgerError::new(R::Open)),
        Err(error) => Err(platform_handoff_child_observation_error(
            error,
            platform_retained_suffix_observation(directory),
            current_identity,
            current_requires_exact_0700,
        )),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_handoff_open_error(
    error: &std::io::Error,
    observation: Result<PlatformSuffixObservation, bridge_core::workflow_history::LedgerError>,
    expected_identity: (u64, u64),
    require_exact_0700: bool,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    match observation {
        Ok(observation)
            if platform_handoff_observation_matches(
                observation,
                expected_identity,
                require_exact_0700,
            ) =>
        {
            platform_bootstrap_error(error, true)
        }
        Ok(_) => LedgerError::new(R::Open),
        Err(error) => error,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn platform_handoff_reopen_directory(
    path: &std::path::Path,
    retained_directory: &std::fs::File,
    expected_identity: (u64, u64),
    require_exact_0700: bool,
) -> Result<GuardedDirectory, bridge_core::workflow_history::LedgerError> {
    match open_platform_directory(path) {
        Ok(file) => {
            let (device, inode, _, _, _) = platform_handoff_retained_directory_observation(
                &file,
                expected_identity,
                require_exact_0700,
            )?;
            Ok(GuardedDirectory {
                file,
                device,
                inode,
            })
        }
        Err(error) => {
            platform_handoff_retained_directory_observation(
                retained_directory,
                expected_identity,
                require_exact_0700,
            )?;
            Err(error)
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn guarded_platform_directory(
    file: std::fs::File,
) -> Result<GuardedDirectory, bridge_core::workflow_history::LedgerError> {
    let (device, inode, _) = platform_directory_identity(&file)?;
    Ok(GuardedDirectory {
        file,
        device,
        inode,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn bootstrap_existing_platform_root(
    selected_root: &std::path::Path,
    canonical_anchor: std::path::PathBuf,
    directory: std::fs::File,
) -> Result<PlatformHistoryBootstrap, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::unix::fs::MetadataExt as _;

    let anchor = guarded_platform_directory(directory)?;
    let selected = std::fs::symlink_metadata(selected_root)
        .map_err(|error| platform_bootstrap_error(&error, true))?;
    if !selected.file_type().is_dir() {
        return Err(LedgerError::new(R::Open));
    }
    if selected.uid() != unsafe { libc::geteuid() } {
        return Err(LedgerError::new(R::ReadOnlyParent));
    }
    if (selected.dev(), selected.ino()) != (anchor.device, anchor.inode) {
        return Err(LedgerError::new(R::Open));
    }
    Ok(PlatformHistoryBootstrap {
        expected_root: canonical_anchor.clone(),
        canonical_anchor,
        anchor,
        suffix: Vec::new(),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn bootstrap_platform_history_root(
    path: &std::path::Path,
) -> Result<PlatformHistoryBootstrap, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let database_name = path
        .file_name()
        .filter(|name| *name == std::ffi::OsStr::new("workflow-history.sqlite"))
        .ok_or_else(|| LedgerError::new(R::Open))?;
    if database_name.as_bytes().contains(&0) {
        return Err(LedgerError::new(R::Open));
    }
    let state_root = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| LedgerError::new(R::Open))?;
    if state_root
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(LedgerError::new(R::Open));
    }

    match std::fs::symlink_metadata(state_root) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                return Err(LedgerError::new(R::Open));
            }
            if metadata.uid() != unsafe { libc::geteuid() } {
                return Err(LedgerError::new(R::ReadOnlyParent));
            }
            let canonical = std::fs::canonicalize(state_root)
                .map_err(|error| platform_bootstrap_error(&error, true))?;
            let directory = open_platform_directory(&canonical)?;
            return bootstrap_existing_platform_root(state_root, canonical, directory);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(platform_bootstrap_error(&error, true)),
    }

    let mut anchor = state_root.to_path_buf();
    let mut suffix = Vec::new();
    loop {
        match std::fs::symlink_metadata(&anchor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let component = match anchor.components().next_back() {
                    Some(std::path::Component::Normal(component)) => component.to_os_string(),
                    _ => return Err(LedgerError::new(R::Open)),
                };
                std::ffi::CString::new(component.as_bytes())
                    .map_err(|_| LedgerError::new(R::Open))?;
                suffix.push(component);
                anchor = anchor
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .to_path_buf();
            }
            Err(error) => return Err(platform_bootstrap_error(&error, true)),
        }
    }

    let canonical_anchor =
        std::fs::canonicalize(&anchor).map_err(|error| platform_bootstrap_error(&error, true))?;
    let anchor_directory = guarded_platform_directory(open_platform_directory(&canonical_anchor)?)?;
    let mut directory = anchor_directory
        .file
        .try_clone()
        .map_err(|error| platform_bootstrap_error(&error, false))?;
    let mut expected_root = canonical_anchor.clone();
    let mut guarded_suffix = Vec::with_capacity(suffix.len());

    for component in suffix.iter().rev() {
        #[cfg(test)]
        let index = guarded_suffix.len();
        expected_root.push(component);
        let name =
            std::ffi::CString::new(component.as_bytes()).map_err(|_| LedgerError::new(R::Open))?;
        #[cfg(test)]
        platform_bootstrap_pause(state_root, PlatformBootstrapPausePoint::BeforeMkdir(index));
        #[cfg(test)]
        if platform_bootstrap_failpoint(PlatformBootstrapFailpoint::UnexpectedIo) {
            return Err(LedgerError::new(R::Io));
        }
        #[cfg(test)]
        if platform_bootstrap_failpoint(PlatformBootstrapFailpoint::HostileEexist) {
            let target = c".";
            let result =
                unsafe { libc::symlinkat(target.as_ptr(), directory.as_raw_fd(), name.as_ptr()) };
            if result != 0 {
                return Err(platform_bootstrap_error(
                    &std::io::Error::last_os_error(),
                    false,
                ));
            }
        }
        let created = loop {
            let result = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) };
            if result == 0 {
                break true;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                break false;
            }
            return Err(platform_bootstrap_error(&error, true));
        };
        #[cfg(test)]
        platform_bootstrap_record_mkdir(state_root, created);
        #[cfg(test)]
        if created {
            platform_bootstrap_pause(state_root, PlatformBootstrapPausePoint::AfterMkdir(index));
        }

        let (entry_device, entry_inode, _, entry_mode) = platform_suffix_entry(&directory, &name)?;
        if created && entry_mode != 0o700 {
            // Owner-bit-masking umasks can leave only the empty entry observed from
            // this mkdirat success. That is residue accounting, not attribution:
            // a same-euid writer may already have substituted this pathname.
            return if entry_mode & !0o700 == 0 {
                Err(LedgerError::new(R::ReadOnlyParent))
            } else {
                Err(LedgerError::new(R::Open))
            };
        }
        #[cfg(test)]
        if platform_bootstrap_failpoint(PlatformBootstrapFailpoint::IdentityMismatch) {
            let raced_away = c".a2a-bridge-bootstrap-raced-away";
            if unsafe {
                libc::renameat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    directory.as_raw_fd(),
                    raced_away.as_ptr(),
                )
            } != 0
                || unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) } != 0
            {
                return Err(platform_bootstrap_error(
                    &std::io::Error::last_os_error(),
                    false,
                ));
            }
        }
        let descriptor = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if descriptor < 0 {
            return Err(platform_bootstrap_error(
                &std::io::Error::last_os_error(),
                true,
            ));
        }
        let next = guarded_platform_directory(unsafe { std::fs::File::from_raw_fd(descriptor) })?;
        let (_, _, next_mode) = platform_directory_identity(&next.file)?;
        let (live_device, live_inode, _, live_mode) = platform_suffix_entry(&directory, &name)?;
        if (next.device, next.inode) != (entry_device, entry_inode)
            || (live_device, live_inode) != (entry_device, entry_inode)
            || (created && (next_mode != 0o700 || live_mode != 0o700))
        {
            return Err(LedgerError::new(R::Open));
        }
        directory = next
            .file
            .try_clone()
            .map_err(|error| platform_bootstrap_error(&error, false))?;
        guarded_suffix.push(GuardedSuffix {
            name: component.clone(),
            c_name: name,
            directory: next,
            require_exact_0700: created,
        });
    }

    // mkdirat success is not an inode capability. A same-euid writer can swap in
    // another already-valid owned 0700 directory before the first observation;
    // Linux/macOS primitives used here cannot distinguish that live directory.
    // The guard therefore never mutates or cleans up a suffix inode based on
    // alleged creation provenance.
    Ok(PlatformHistoryBootstrap {
        canonical_anchor,
        expected_root,
        anchor: anchor_directory,
        suffix: guarded_suffix,
    })
}

fn canonical_history_write_path(
    path: &std::path::Path,
) -> Result<std::path::PathBuf, bridge_core::workflow_history::LedgerError> {
    canonical_history_write_path_with_namespace_guard(path, false)
}

fn canonical_history_write_path_with_namespace_guard(
    path: &std::path::Path,
    namespace_guarded: bool,
) -> Result<std::path::PathBuf, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let file_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| LedgerError::new(R::Open))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let canonical_parent = std::fs::canonicalize(parent).map_err(|error| {
        if namespace_guarded {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                platform_bootstrap_error(&error, true)
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                LedgerError::new(R::Open)
            }
        } else if error.kind() == std::io::ErrorKind::NotFound {
            LedgerError::new(R::ReadOnlyParent)
        } else {
            history_io_error_with_permission(&error, R::Open, R::ReadOnlyParent)
        }
    })?;
    let canonical = canonical_parent.join(file_name);
    preflight_history_path(&canonical)?;
    Ok(canonical)
}

fn canonical_history_path(
    path: &std::path::Path,
) -> Result<std::path::PathBuf, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let file_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| LedgerError::new(R::Open))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let canonical_parent = std::fs::canonicalize(parent)
        .map_err(|error| history_io_error_with_permission(&error, R::Open, R::ReadOnlyParent))?;
    let canonical = canonical_parent.join(file_name);
    preflight_history_path(&canonical)?;
    Ok(canonical)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn history_parent_permission_error(
    error: &std::io::Error,
    fallback: bridge_core::workflow_history::LedgerUnavailableReason,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    if error.kind() == std::io::ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(libc::EROFS)
    {
        LedgerError::new(R::ReadOnlyParent)
    } else {
        LedgerError::new(fallback)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn history_parent_open_error(error: &std::io::Error) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    if error.kind() == std::io::ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(libc::EROFS)
    {
        LedgerError::new(R::ReadOnlyParent)
    } else if matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    ) {
        LedgerError::new(R::Open)
    } else {
        LedgerError::new(R::Io)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn history_child_name(
    database_name: &std::ffi::OsStr,
    suffix: &str,
) -> Result<std::ffi::CString, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::unix::ffi::OsStrExt as _;

    let mut name = database_name.to_os_string();
    name.push(suffix);
    let bytes = name.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&b'/') {
        return Err(LedgerError::new(R::Open));
    }
    std::ffi::CString::new(bytes).map_err(|_| LedgerError::new(R::Open))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn history_file_identity(
    file: &std::fs::File,
    require_zero: bool,
    require_mode: Option<u32>,
    require_linked: bool,
) -> Result<(u64, u64), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::unix::fs::MetadataExt as _;

    let metadata = file
        .metadata()
        .map_err(|error| history_parent_permission_error(&error, R::Io))?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || (require_linked && metadata.nlink() != 1)
        || (!require_linked && metadata.nlink() != 0)
        || (require_zero && metadata.len() != 0)
        || require_mode.is_some_and(|mode| metadata.mode() & 0o777 != mode)
    {
        return Err(LedgerError::new(R::Open));
    }
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn history_entry_identity(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
    require_directory: bool,
    missing: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<(u64, u64, u64, u32), bridge_core::workflow_history::LedgerError> {
    history_entry_identity_if_present(directory, name, require_directory)?
        .ok_or_else(|| bridge_core::workflow_history::LedgerError::new(missing))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)]
fn history_entry_identity_if_present(
    directory: &std::fs::File,
    name: &std::ffi::CStr,
    require_directory: bool,
) -> Result<Option<(u64, u64, u64, u32)>, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    use std::os::fd::AsRawFd as _;

    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(history_parent_permission_error(&error, R::Io));
    }
    let stat = unsafe { stat.assume_init() };
    let file_type = stat.st_mode & libc::S_IFMT;
    let expected = if require_directory {
        libc::S_IFDIR
    } else {
        libc::S_IFREG
    };
    if file_type != expected || stat.st_uid != unsafe { libc::geteuid() } {
        return Err(LedgerError::new(R::Open));
    }
    Ok(Some((
        stat.st_dev as u64,
        stat.st_ino as u64,
        stat.st_nlink as u64,
        stat.st_mode as u32 & 0o777,
    )))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn history_random_bytes() -> Result<[u8; 32], bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    #[cfg(test)]
    {
        let injected = HISTORY_PARENT_PROOF_TEST_HOOKS.with(|slot| {
            let mut hooks = slot.borrow_mut();
            if hooks.failpoint == Some(HistoryParentProofFailpoint::Random) {
                hooks.failpoint = None;
                return Err(LedgerError::new(R::Io));
            }
            Ok(hooks.random_names.pop_front())
        })?;
        if let Some(bytes) = injected {
            return Ok(bytes);
        }
    }

    let mut bytes = [0_u8; 32];
    #[cfg(target_os = "linux")]
    {
        let mut offset = 0;
        while offset < bytes.len() {
            let result = unsafe {
                libc::getrandom(bytes[offset..].as_mut_ptr().cast(), bytes.len() - offset, 0)
            };
            if result < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(LedgerError::new(R::Io));
            }
            if result == 0 {
                return Err(LedgerError::new(R::Io));
            }
            offset += result as usize;
        }
    }
    #[cfg(target_os = "macos")]
    loop {
        let result = unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) };
        if result == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(LedgerError::new(R::Io));
        }
    }
    Ok(bytes)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
// Ordinary returned errors explicitly run the identity-checked cleanup path,
// with Drop making one backstop attempt. SIGKILL, persistent kernel failure, or
// a concurrently mutated trusted-parent namespace can still leave the empty
// owner-only proof entry; this guard does not close that residual race.
struct HistoryProofCleanup<'a> {
    directory: &'a std::fs::File,
    file: std::fs::File,
    name: std::ffi::CString,
    linked: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl HistoryProofCleanup<'_> {
    fn cleanup(&mut self) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::AsRawFd as _;

        if !self.linked {
            return Ok(());
        }
        if unsafe { libc::fchmod(self.file.as_raw_fd(), 0o600) } != 0 {
            return Err(history_parent_permission_error(
                &std::io::Error::last_os_error(),
                R::Io,
            ));
        }
        let fd_identity = history_file_identity(&self.file, true, Some(0o600), true)?;
        let (entry_device, entry_inode, links, mode) =
            history_entry_identity(self.directory, &self.name, false, R::Io)?;
        if links != 1 || mode != 0o600 || fd_identity != (entry_device, entry_inode) {
            return Err(LedgerError::new(R::Open));
        }
        #[cfg(test)]
        if history_parent_proof_failpoint(HistoryParentProofFailpoint::BeforeUnlink) {
            return Err(LedgerError::new(R::Io));
        }
        let result = unsafe { libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0) };
        if result != 0 {
            return Err(history_parent_permission_error(
                &std::io::Error::last_os_error(),
                R::Io,
            ));
        }
        self.linked = false;
        history_file_identity(&self.file, true, Some(0o600), false)?;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for HistoryProofCleanup<'_> {
    fn drop(&mut self) {
        if self.linked {
            let _ = self.cleanup();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl PlatformHistoryBootstrap {
    fn final_directory(&self) -> &GuardedDirectory {
        self.suffix
            .last()
            .map(|suffix| &suffix.directory)
            .unwrap_or(&self.anchor)
    }

    fn revalidate_for_handoff(
        &self,
        parent: &HistoryParent,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        if parent.canonical_parent != self.expected_root {
            return Err(LedgerError::new(R::Open));
        }

        platform_handoff_retained_directory_observation(
            &self.anchor.file,
            (self.anchor.device, self.anchor.inode),
            false,
        )?;
        let reopened_anchor = platform_handoff_reopen_directory(
            &self.canonical_anchor,
            &self.anchor.file,
            (self.anchor.device, self.anchor.inode),
            false,
        )?;

        let mut walked_root = self.canonical_anchor.clone();
        let mut current = reopened_anchor.file;
        let mut current_identity = (self.anchor.device, self.anchor.inode);
        let mut current_requires_exact_0700 = false;
        for suffix in &self.suffix {
            walked_root.push(&suffix.name);
            #[cfg(test)]
            let index = self
                .suffix
                .iter()
                .position(|candidate| std::ptr::eq(candidate, suffix))
                .expect("the handoff suffix comes from the retained suffix list");
            #[cfg(test)]
            platform_bootstrap_pause(
                &self.expected_root,
                PlatformBootstrapPausePoint::BeforeHandoffParentCheck(index),
            );
            platform_handoff_retained_directory_observation(
                &current,
                current_identity,
                current_requires_exact_0700,
            )?;
            #[cfg(test)]
            platform_bootstrap_pause(
                &self.expected_root,
                PlatformBootstrapPausePoint::BeforeHandoffChildLookup(index),
            );
            let (entry_device, entry_inode, _, _, entry_mode) = platform_handoff_child_observation(
                &current,
                &suffix.c_name,
                current_identity,
                current_requires_exact_0700,
                (suffix.directory.device, suffix.directory.inode),
                suffix.require_exact_0700,
            )?;
            platform_handoff_retained_directory_observation(
                &suffix.directory.file,
                (suffix.directory.device, suffix.directory.inode),
                suffix.require_exact_0700,
            )?;
            let descriptor = unsafe {
                libc::openat(
                    current.as_raw_fd(),
                    suffix.c_name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if descriptor < 0 {
                let open_error = std::io::Error::last_os_error();
                return Err(platform_handoff_open_error(
                    &open_error,
                    platform_handoff_child_observation(
                        &current,
                        &suffix.c_name,
                        current_identity,
                        current_requires_exact_0700,
                        (suffix.directory.device, suffix.directory.inode),
                        suffix.require_exact_0700,
                    ),
                    (suffix.directory.device, suffix.directory.inode),
                    suffix.require_exact_0700,
                ));
            }
            let next_file = unsafe { std::fs::File::from_raw_fd(descriptor) };
            let (next_device, next_inode, _, _, next_mode) =
                platform_handoff_retained_directory_observation(
                    &next_file,
                    (suffix.directory.device, suffix.directory.inode),
                    suffix.require_exact_0700,
                )?;
            let next = GuardedDirectory {
                file: next_file,
                device: next_device,
                inode: next_inode,
            };
            #[cfg(test)]
            platform_bootstrap_pause(
                &self.expected_root,
                PlatformBootstrapPausePoint::AfterHandoffChildOpen(index),
            );
            let (live_device, live_inode, _, _, live_mode) = platform_handoff_child_observation(
                &current,
                &suffix.c_name,
                current_identity,
                current_requires_exact_0700,
                (suffix.directory.device, suffix.directory.inode),
                suffix.require_exact_0700,
            )?;
            let (retained_device, retained_inode, retained_uid, retained_type, retained_mode) =
                platform_handoff_retained_directory_observation(
                    &suffix.directory.file,
                    (suffix.directory.device, suffix.directory.inode),
                    suffix.require_exact_0700,
                )?;
            if (entry_device, entry_inode) != (suffix.directory.device, suffix.directory.inode)
                || (next.device, next.inode) != (suffix.directory.device, suffix.directory.inode)
                || (live_device, live_inode) != (suffix.directory.device, suffix.directory.inode)
                || retained_type != PLATFORM_DIRECTORY_FILE_TYPE
                || retained_uid != unsafe { libc::geteuid() }
                || (retained_device, retained_inode)
                    != (suffix.directory.device, suffix.directory.inode)
                || (suffix.require_exact_0700
                    && (entry_mode != 0o700
                        || next_mode != 0o700
                        || live_mode != 0o700
                        || retained_mode != 0o700))
            {
                return Err(LedgerError::new(R::Open));
            }
            current = next.file;
            current_identity = (suffix.directory.device, suffix.directory.inode);
            current_requires_exact_0700 = suffix.require_exact_0700;
        }
        if walked_root != self.expected_root {
            return Err(LedgerError::new(R::Open));
        }

        let final_directory = self.final_directory();
        let final_requires_exact_0700 = self
            .suffix
            .last()
            .is_some_and(|suffix| suffix.require_exact_0700);
        let (final_device, final_inode, _, _, _) = platform_handoff_retained_directory_observation(
            &current,
            (final_directory.device, final_directory.inode),
            final_requires_exact_0700,
        )?;
        if (final_device, final_inode) != (final_directory.device, final_directory.inode)
            || (parent.device, parent.inode) != (final_directory.device, final_directory.inode)
        {
            return Err(LedgerError::new(R::Open));
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl HistoryParent {
    fn open(path: &std::path::Path) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

        let canonical_parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| LedgerError::new(R::Open))?
            .to_path_buf();
        let database_name = path
            .file_name()
            .filter(|name| !name.is_empty() && !name.as_bytes().contains(&b'/'))
            .ok_or_else(|| LedgerError::new(R::Open))?
            .to_os_string();
        let mut options = std::fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let directory = options
            .open(&canonical_parent)
            .map_err(|error| history_parent_open_error(&error))?;
        let metadata = directory
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        if !metadata.is_dir() {
            return Err(LedgerError::new(R::Open));
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(LedgerError::new(R::ReadOnlyParent));
        }
        Ok(Self {
            directory,
            canonical_parent,
            database_name,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn prove(path: &std::path::Path) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::prove_with_bootstrap(path, None)
    }

    fn prove_with_bootstrap(
        path: &std::path::Path,
        bootstrap: Option<PlatformHistoryBootstrap>,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::fmt::Write as _;
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        let parent = Self::open(path)?;
        if let Some(bootstrap) = bootstrap.as_ref() {
            #[cfg(test)]
            platform_bootstrap_pause(
                &bootstrap.expected_root,
                PlatformBootstrapPausePoint::BeforeHandoff,
            );
            bootstrap.revalidate_for_handoff(&parent)?;
        }
        for _ in 0..HISTORY_PARENT_PROOF_ATTEMPTS {
            let random = history_random_bytes()?;
            let mut encoded = String::with_capacity(64);
            for byte in random {
                write!(&mut encoded, "{byte:02x}").map_err(|_| LedgerError::new(R::Io))?;
            }
            let name = std::ffi::CString::new(format!("{HISTORY_PARENT_PROOF_PREFIX}{encoded}"))
                .map_err(|_| LedgerError::new(R::Open))?;
            let descriptor = unsafe {
                libc::openat(
                    parent.directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if descriptor < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(history_parent_permission_error(&error, R::Io));
            }
            let file = unsafe { std::fs::File::from_raw_fd(descriptor) };
            let mut cleanup = HistoryProofCleanup {
                directory: &parent.directory,
                file,
                name,
                linked: true,
            };
            let validation = (|| {
                if unsafe { libc::fchmod(cleanup.file.as_raw_fd(), 0o600) } != 0 {
                    return Err(history_parent_permission_error(
                        &std::io::Error::last_os_error(),
                        R::Io,
                    ));
                }
                let fd_identity = history_file_identity(&cleanup.file, true, Some(0o600), true)?;
                let (entry_device, entry_inode, links, mode) =
                    history_entry_identity(&parent.directory, &cleanup.name, false, R::Io)?;
                if links != 1 || mode != 0o600 || fd_identity != (entry_device, entry_inode) {
                    return Err(LedgerError::new(R::Open));
                }
                #[cfg(test)]
                if history_parent_proof_failpoint(HistoryParentProofFailpoint::AfterValidatedCreate)
                {
                    return Err(LedgerError::new(R::Io));
                }
                Ok(())
            })();
            if let Err(error) = validation {
                let cleanup_result = cleanup.cleanup();
                return Err(cleanup_result.err().unwrap_or(error));
            }
            cleanup.cleanup()?;
            drop(cleanup);
            parent.revalidate()?;
            return Ok(parent);
        }
        Err(LedgerError::new(R::Collision))
    }

    fn revalidate(&self) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

        let mut options = std::fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let reopened = options
            .open(&self.canonical_parent)
            .map_err(|error| history_parent_open_error(&error))?;
        let metadata = reopened
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        if !metadata.is_dir() || metadata.dev() != self.device || metadata.ino() != self.inode {
            return Err(LedgerError::new(R::Open));
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(LedgerError::new(R::ReadOnlyParent));
        }
        Ok(())
    }

    fn open_file(
        &self,
        suffix: &str,
        create: bool,
        fallback: bridge_core::workflow_history::LedgerUnavailableReason,
        permission: bridge_core::workflow_history::LedgerUnavailableReason,
    ) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        let name = history_child_name(&self.database_name, suffix)?;
        #[cfg(test)]
        use std::os::unix::ffi::OsStrExt as _;
        #[cfg(test)]
        let test_path = self
            .canonical_parent
            .join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        let mut state = HistoryFileOpenState::Existing;
        #[cfg(test)]
        let mut reopening = false;
        #[cfg(test)]
        let mut paused_after_actual_existing_not_found = false;
        let descriptor = 'open: {
            for _ordinal in 1..=HISTORY_FILE_OPEN_ATTEMPTS {
                #[cfg(test)]
                match state {
                    HistoryFileOpenState::Existing if reopening => history_file_open_pause(
                        &test_path,
                        HistoryFileOpenPausePoint::BeforeExistingReopen,
                    )?,
                    HistoryFileOpenState::ExclusiveCreate => history_file_open_pause(
                        &test_path,
                        HistoryFileOpenPausePoint::BeforeExclusiveCreate,
                    )?,
                    HistoryFileOpenState::Existing => {}
                }

                #[cfg(test)]
                let injected = history_file_open_injected_errno(&test_path, state);
                #[cfg(not(test))]
                let injected: Option<i32> = None;
                let (descriptor, error, _actual_syscall) = if let Some(errno) = injected {
                    (-1, Some(std::io::Error::from_raw_os_error(errno)), false)
                } else {
                    let flags = match state {
                        HistoryFileOpenState::Existing => {
                            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC
                        }
                        HistoryFileOpenState::ExclusiveCreate => {
                            libc::O_RDWR
                                | libc::O_CREAT
                                | libc::O_EXCL
                                | libc::O_NOFOLLOW
                                | libc::O_CLOEXEC
                        }
                    };
                    let descriptor = unsafe {
                        libc::openat(self.directory.as_raw_fd(), name.as_ptr(), flags, 0o600)
                    };
                    let error = (descriptor < 0).then(std::io::Error::last_os_error);
                    (descriptor, error, true)
                };
                #[cfg(test)]
                history_file_open_record(
                    &test_path,
                    HistoryFileOpenObservation {
                        state,
                        ordinal: _ordinal,
                        actual_syscall: _actual_syscall,
                        outcome: error.as_ref().map_or(
                            HistoryFileOpenObservedOutcome::Opened,
                            |error| {
                                HistoryFileOpenObservedOutcome::Errno(
                                    error.raw_os_error().unwrap_or(libc::EIO),
                                )
                            },
                        ),
                    },
                );
                if descriptor >= 0 {
                    break 'open descriptor;
                }
                let error = error.expect("a failed open must retain its OS error");
                match state {
                    HistoryFileOpenState::Existing => {
                        if error.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if error.kind() == std::io::ErrorKind::NotFound {
                            #[cfg(test)]
                            if _actual_syscall && !paused_after_actual_existing_not_found {
                                paused_after_actual_existing_not_found = true;
                                history_file_open_pause(
                                    &test_path,
                                    HistoryFileOpenPausePoint::AfterInitialExistingNotFound,
                                )?;
                            }
                            if !create {
                                return Err(history_io_error_with_permission(
                                    &error, fallback, permission,
                                ));
                            }
                            state = HistoryFileOpenState::ExclusiveCreate;
                            #[cfg(test)]
                            {
                                reopening = false;
                            }
                            continue;
                        }
                        return Err(history_io_error_with_permission(
                            &error, fallback, permission,
                        ));
                    }
                    HistoryFileOpenState::ExclusiveCreate => {
                        if error.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
                        ) {
                            state = HistoryFileOpenState::Existing;
                            #[cfg(test)]
                            {
                                reopening = true;
                            }
                            continue;
                        }
                        return Err(history_parent_permission_error(&error, fallback));
                    }
                }
            }
            return Err(LedgerError::new(fallback));
        };
        let file = unsafe { std::fs::File::from_raw_fd(descriptor) };
        #[cfg(test)]
        history_file_open_pause(&test_path, HistoryFileOpenPausePoint::BeforeFdValidation)?;
        let fd_identity = history_file_identity(&file, false, None, true)?;
        #[cfg(test)]
        history_file_open_pause(&test_path, HistoryFileOpenPausePoint::AfterFdValidation)?;
        let (entry_device, entry_inode, links, _) =
            history_entry_identity(&self.directory, &name, false, R::Open)?;
        if links != 1 || fd_identity != (entry_device, entry_inode) {
            return Err(LedgerError::new(R::Open));
        }
        Ok(file)
    }

    fn open_directory(
        &self,
        suffix: &str,
    ) -> Result<HistoryDirectory, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::{AsRawFd as _, FromRawFd as _};
        use std::os::unix::fs::MetadataExt as _;

        let name = history_child_name(&self.database_name, suffix)?;
        let created = unsafe { libc::mkdirat(self.directory.as_raw_fd(), name.as_ptr(), 0o700) };
        if created != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(history_parent_permission_error(&error, R::Io));
            }
        }
        let descriptor = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if descriptor < 0 {
            return Err(history_parent_permission_error(
                &std::io::Error::last_os_error(),
                R::Open,
            ));
        }
        let directory = unsafe { std::fs::File::from_raw_fd(descriptor) };
        let metadata = directory
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        let (entry_device, entry_inode, _, _) =
            history_entry_identity(&self.directory, &name, true, R::Io)?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || (metadata.dev(), metadata.ino()) != (entry_device, entry_inode)
        {
            return Err(LedgerError::new(R::Open));
        }
        if unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
            return Err(history_parent_permission_error(
                &std::io::Error::last_os_error(),
                R::Io,
            ));
        }
        let current = directory
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        let (current_device, current_inode, _, mode) =
            history_entry_identity(&self.directory, &name, true, R::Io)?;
        if !current.is_dir()
            || current.uid() != unsafe { libc::geteuid() }
            || current.mode() & 0o777 != 0o700
            || mode != 0o700
            || (current.dev(), current.ino()) != (current_device, current_inode)
            || (current_device, current_inode) != (entry_device, entry_inode)
        {
            return Err(LedgerError::new(R::Open));
        }
        Ok(HistoryDirectory {
            directory,
            device: entry_device,
            inode: entry_inode,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl HistoryDirectory {
    fn revalidate(&self) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::unix::fs::MetadataExt as _;

        let metadata = self
            .directory
            .metadata()
            .map_err(|error| history_parent_permission_error(&error, R::Io))?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o777 != 0o700
            || metadata.dev() != self.device
            || metadata.ino() != self.inode
        {
            return Err(LedgerError::new(R::Open));
        }
        Ok(())
    }

    fn lock_name(
        id: &bridge_core::ids::AttemptId,
    ) -> Result<std::ffi::CString, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let value = format!("{}.lock", id.as_str());
        if value.as_bytes().contains(&b'/') {
            return Err(LedgerError::new(R::Open));
        }
        std::ffi::CString::new(value).map_err(|_| LedgerError::new(R::Open))
    }

    fn open_lock(
        &self,
        id: &bridge_core::ids::AttemptId,
        create: bool,
    ) -> Result<Option<std::fs::File>, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        self.revalidate()?;
        let name = Self::lock_name(id)?;
        let mut descriptor = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if descriptor < 0 {
            let first = std::io::Error::last_os_error();
            if first.kind() != std::io::ErrorKind::NotFound {
                return Err(history_io_error_with_permission(
                    &first,
                    R::Io,
                    R::ReadOnlyLock,
                ));
            }
            if !create {
                return Ok(None);
            }
            descriptor = unsafe {
                libc::openat(
                    self.directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if descriptor < 0 {
                return Err(history_parent_permission_error(
                    &std::io::Error::last_os_error(),
                    R::Io,
                ));
            }
        }
        let file = unsafe { std::fs::File::from_raw_fd(descriptor) };
        let fd_identity = history_file_identity(&file, false, None, true)?;
        let (entry_device, entry_inode, links, _) =
            history_entry_identity(&self.directory, &name, false, R::Io)?;
        if links != 1 || fd_identity != (entry_device, entry_inode) {
            return Err(LedgerError::new(R::Open));
        }
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
            return Err(history_io_error_with_permission(
                &std::io::Error::last_os_error(),
                R::Io,
                R::ReadOnlyLock,
            ));
        }
        let fd_identity = history_file_identity(&file, false, Some(0o600), true)?;
        let (current_device, current_inode, links, mode) =
            history_entry_identity(&self.directory, &name, false, R::Io)?;
        if links != 1
            || mode != 0o600
            || fd_identity != (current_device, current_inode)
            || (current_device, current_inode) != (entry_device, entry_inode)
        {
            return Err(LedgerError::new(R::Open));
        }
        Ok(Some(file))
    }

    fn unlink_exact(
        &self,
        id: &bridge_core::ids::AttemptId,
        file: &std::fs::File,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use std::os::fd::AsRawFd as _;

        self.revalidate()?;
        let name = Self::lock_name(id)?;
        let fd_identity = history_file_identity(file, false, Some(0o600), true)?;
        let (entry_device, entry_inode, links, mode) =
            history_entry_identity(&self.directory, &name, false, R::Io)?;
        if links != 1 || mode != 0o600 || fd_identity != (entry_device, entry_inode) {
            return Err(LedgerError::new(R::Open));
        }
        let result = unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            return Err(history_io_error_with_permission(
                &error,
                R::Io,
                R::ReadOnlyParent,
            ));
        }
        history_file_identity(file, false, Some(0o600), false)?;
        #[cfg(test)]
        HISTORY_ATTEMPT_ZERO_LINK_PROOFS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn unlink_stale(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        use fs2::FileExt as _;

        let Some(file) = self.open_lock(id, false)? else {
            return Ok(());
        };
        match file.try_lock_exclusive() {
            Ok(()) => self.unlink_exact(id, &file),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                Err(LedgerError::new(R::Locked))
            }
            Err(error) => Err(history_lock_error(&error)),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl HistoryDirectory {
    fn open_lock(
        &self,
        _id: &bridge_core::ids::AttemptId,
        _create: bool,
    ) -> Result<Option<std::fs::File>, bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }

    fn unlink_exact(
        &self,
        _id: &bridge_core::ids::AttemptId,
        _file: &std::fs::File,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }

    fn unlink_stale(
        &self,
        _id: &bridge_core::ids::AttemptId,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl HistoryParent {
    fn open(path: &std::path::Path) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::prove(path)
    }
    fn prove(_path: &std::path::Path) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }

    fn prove_with_bootstrap(
        _path: &std::path::Path,
        _bootstrap: Option<PlatformHistoryBootstrap>,
    ) -> Result<Self, bridge_core::workflow_history::LedgerError> {
        Self::prove(_path)
    }

    fn open_file(
        &self,
        _suffix: &str,
        _create: bool,
        _fallback: bridge_core::workflow_history::LedgerUnavailableReason,
        _permission: bridge_core::workflow_history::LedgerUnavailableReason,
    ) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }

    fn open_directory(
        &self,
        _suffix: &str,
    ) -> Result<HistoryDirectory, bridge_core::workflow_history::LedgerError> {
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ))
    }
}

fn preflight_history_path(
    path: &std::path::Path,
) -> Result<bool, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    fn regular_single_link(
        path: &std::path::Path,
        require_effective_owner: bool,
    ) -> Result<bool, LedgerError> {
        #[cfg(not(unix))]
        let _ = require_effective_owner;
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(LedgerError::new(R::Open));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.nlink() != 1
                        || (require_effective_owner && metadata.uid() != unsafe { libc::geteuid() })
                    {
                        return Err(LedgerError::new(R::Open));
                    }
                }
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(history_io_error_with_permission(
                &error,
                R::Open,
                R::Permission,
            )),
        }
    }

    // The canonical parent is the trust boundary: these no-follow probes reject
    // existing aliases, but cannot pin SQLite-managed sidecars against a
    // concurrently hostile writer that can replace entries in that directory.
    let database_exists = regular_single_link(path, false)?;
    for (suffix, require_effective_owner) in [
        ("-wal", true),
        ("-shm", true),
        ("-journal", false),
        (".lock", false),
        (".schema.lock", false),
        (".admission.lock", false),
    ] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        regular_single_link(std::path::Path::new(&sidecar), require_effective_owner)?;
    }
    let attempt_locks = history_attempt_lock_dir(path);
    match std::fs::symlink_metadata(&attempt_locks) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(LedgerError::new(R::Open)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(history_io_error_with_permission(
                &error,
                R::Open,
                R::Permission,
            ));
        }
    }
    Ok(database_exists)
}

#[cfg(all(test, unix))]
fn open_history_owned_file(
    path: &std::path::Path,
    fallback: bridge_core::workflow_history::LedgerUnavailableReason,
    permission: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<std::fs::File, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|error| history_io_error_with_permission(&error, fallback, permission))?;
    let metadata = file
        .metadata()
        .map_err(|error| history_io_error_with_permission(&error, fallback, permission))?;
    if !metadata.is_file() {
        return Err(LedgerError::new(R::Open));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(LedgerError::new(R::Open));
        }
    }
    Ok(file)
}

fn history_io_error_with_permission(
    error: &std::io::Error,
    fallback: bridge_core::workflow_history::LedgerUnavailableReason,
    permission: bridge_core::workflow_history::LedgerUnavailableReason,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    #[cfg(unix)]
    let permission_denied = error.kind() == std::io::ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(libc::EROFS);
    #[cfg(not(unix))]
    let permission_denied = error.kind() == std::io::ErrorKind::PermissionDenied;
    let reason = match error.kind() {
        _ if permission_denied => permission,
        std::io::ErrorKind::WouldBlock => R::Locked,
        _ => fallback,
    };
    LedgerError::new(reason)
}

fn history_lock_error(error: &std::io::Error) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    let reason = match error.kind() {
        std::io::ErrorKind::WouldBlock => R::Locked,
        std::io::ErrorKind::Unsupported => R::AdvisoryLockUnsupported,
        std::io::ErrorKind::PermissionDenied => R::ReadOnlyLock,
        _ => R::AdvisoryLockIo,
    };
    LedgerError::new(reason)
}

#[cfg(unix)]
fn set_history_file_permissions(
    file: &std::fs::File,
    mode: u32,
    permission: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::PermissionsExt;

    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(|error| history_io_error_with_permission(&error, R::Io, permission))
}

#[cfg(unix)]
fn set_history_permissions(
    path: &std::path::Path,
    mode: u32,
    permission: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| history_io_error_with_permission(&error, R::Io, permission))
}

#[cfg(unix)]
fn set_history_sidecar_permissions(
    path: &std::path::Path,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar = std::path::PathBuf::from(sidecar);
        if sidecar.exists() {
            set_history_permissions(&sidecar, 0o600, R::ReadOnlyDatabase)?;
        }
    }
    Ok(())
}

fn history_error(error: &rusqlite::Error) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    if let rusqlite::Error::SqliteFailure(sqlite, _) = error {
        let reason = match sqlite.code {
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => R::Locked,
            rusqlite::ErrorCode::ReadOnly => R::ReadOnlyDatabase,
            rusqlite::ErrorCode::PermissionDenied
            | rusqlite::ErrorCode::AuthorizationForStatementDenied => R::Permission,
            rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase => {
                R::Corruption
            }
            rusqlite::ErrorCode::CannotOpen => R::Open,
            rusqlite::ErrorCode::SchemaChanged => R::Migration,
            rusqlite::ErrorCode::FileLockingProtocolFailed
            | rusqlite::ErrorCode::NoLargeFileSupport => R::AdvisoryLockUnsupported,
            rusqlite::ErrorCode::SystemIoFailure => R::Io,
            rusqlite::ErrorCode::DiskFull => R::Io,
            _ => R::Io,
        };
        let extended = sqlite.extended_code;
        return LedgerError::with_sqlite_codes(reason, extended & 0xff, extended);
    }
    let message = error.to_string().to_ascii_lowercase();
    let reason = if message.contains("locked") || message.contains("busy") {
        R::Locked
    } else if message.contains("permission") {
        R::Permission
    } else if message.contains("read-only") || message.contains("readonly") {
        R::ReadOnlyDatabase
    } else if message.contains("corrupt") || message.contains("not a database") {
        R::Corruption
    } else if message.contains("schema") || message.contains("no such table") {
        R::Migration
    } else {
        R::Io
    };
    LedgerError::new(reason)
}

fn history_migration_error(error: &rusqlite::Error) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let mapped = history_error(error);
    // Only SQL/schema failures become migration failures. Preserve CANTOPEN,
    // IOERR (including extended variants), read-only, lock, capacity, and
    // corruption classifications together with their exact SQLite codes.
    if let rusqlite::Error::SqliteFailure(sqlite, _)
    | rusqlite::Error::SqlInputError { error: sqlite, .. } = error
    {
        if matches!(
            sqlite.code,
            rusqlite::ErrorCode::Unknown
                | rusqlite::ErrorCode::SchemaChanged
                | rusqlite::ErrorCode::ConstraintViolation
                | rusqlite::ErrorCode::TypeMismatch
        ) {
            return LedgerError::with_sqlite_codes(
                R::Migration,
                sqlite.extended_code & 0xff,
                sqlite.extended_code,
            );
        }
    }
    mapped
}

fn history_attempt_read_error(
    error: &rusqlite::Error,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    // The statement itself is schema-sensitive, while a value that cannot be
    // decoded into the declared projection is persisted-row corruption.
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("invalid column type")
        || message.contains("conversion error")
        || message.contains("out of range")
        || message.contains("utf-8")
    {
        LedgerError::new(R::Corruption)
    } else {
        history_migration_error(error)
    }
}

fn schema_migration_error(
    error: &SchemaMigrationError,
) -> bridge_core::workflow_history::LedgerError {
    match error {
        SchemaMigrationError::Sqlite(error) => history_migration_error(error),
        SchemaMigrationError::Validation(
            MigrationValidationError::MalformedLocator
            | MigrationValidationError::ConflictingAuthority
            | MigrationValidationError::AllocationKind
            | MigrationValidationError::AllocationSchema,
        ) => bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Migration,
        ),
        SchemaMigrationError::Validation(MigrationValidationError::CapacityProtected) => {
            bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected,
            )
        }
        SchemaMigrationError::Validation(MigrationValidationError::UnsupportedConfiguration) => {
            bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::UnsupportedConfiguration,
            )
        }
        SchemaMigrationError::Validation(MigrationValidationError::Corruption) => {
            bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
            )
        }
    }
}

fn settle_served_attempt_unavailable(
    conn: &rusqlite::Connection,
    task: &TaskId,
    attempt: &bridge_core::ids::AttemptId,
    reason: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let prior: Option<String> = conn
        .query_row(
            "SELECT locator_json FROM task_attempt_locators WHERE task_id=?1",
            rusqlite::params![task.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| history_error(&error))?;
    let mut locator: bridge_core::task_store::TaskAttemptLocator =
        serde_json::from_str(&prior.ok_or_else(|| LedgerError::new(R::Corruption))?)
            .map_err(|_| LedgerError::new(R::Corruption))?;
    if &locator.identity.attempt_id != attempt {
        return Err(LedgerError::new(R::Corruption));
    }
    locator.telemetry_unavailable = Some(reason);
    let json = serde_json::to_string(&locator).map_err(|_| LedgerError::new(R::Schema))?;
    let identity_changed = conn
        .execute(
            "UPDATE attempt_identities
             SET history_disposition=CASE WHEN history_disposition=0 THEN 2
                                          ELSE history_disposition END,
                 history_unavailable_reason=CASE WHEN history_disposition=0 THEN ?3
                                                 ELSE history_unavailable_reason END
             WHERE attempt_id=?1 AND task_id=?2 AND owner_surface='served_task'
               AND (history_disposition IN (0, 1)
                    OR (history_disposition=2 AND history_unavailable_reason=?3))",
            rusqlite::params![attempt.as_str(), task.as_str(), reason.as_str()],
        )
        .map_err(|error| history_error(&error))?;
    if identity_changed != 1 {
        return Err(LedgerError::new(R::Corruption));
    }
    let locator_changed = conn
        .execute(
            "UPDATE task_attempt_locators SET locator_json=?2 WHERE task_id=?1",
            rusqlite::params![task.as_str(), json],
        )
        .map_err(|error| history_error(&error))?;
    if locator_changed != 1 {
        return Err(LedgerError::new(R::Corruption));
    }
    Ok(())
}

fn commit_served_reservation_refusal<T>(
    tx: rusqlite::Transaction<'_>,
    row: &bridge_core::workflow_history::AttemptReservation,
    reason: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<T, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let task = row
        .task_id
        .as_ref()
        .ok_or_else(|| LedgerError::new(R::Schema))?;
    settle_served_attempt_unavailable(&tx, task, &row.identity.attempt_id, reason)?;
    tx.commit().map_err(|error| history_error(&error))?;
    Err(LedgerError::new(reason))
}

struct PersistedReservationProjection<'a> {
    attempt_id: &'a str,
    execution_id: &'a str,
    parent_attempt_id: Option<&'a str>,
    ordinal: i64,
    task_id: Option<&'a str>,
    workflow: &'a str,
    task_class: &'a str,
    surface: &'a str,
    policy: &'a str,
    workload_fingerprint: &'a str,
    workload_fingerprint_complete: i64,
    started_ms: i64,
    pinned: i64,
    reservation_json: &'a str,
    authority_attempt_id: Option<&'a str>,
    authority_execution_id: Option<&'a str>,
    authority_ordinal: Option<i64>,
    authority_task_id: Option<&'a str>,
    authority_surface: Option<&'a str>,
    authority_history_disposition: Option<i64>,
}

fn history_persisted_bool(value: i64) -> Result<bool, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(LedgerError::new(R::Corruption)),
    }
}

fn validate_persisted_reservation(
    row: PersistedReservationProjection<'_>,
    expected_attempt: Option<&bridge_core::ids::AttemptId>,
    expected_task: Option<&bridge_core::ids::TaskId>,
) -> Result<
    bridge_core::workflow_history::AttemptReservation,
    bridge_core::workflow_history::LedgerError,
> {
    use bridge_core::workflow_history::{
        AttemptReservation, LedgerError, LedgerUnavailableReason as R,
    };

    let corruption = || LedgerError::new(R::Corruption);
    let reservation = serde_json::from_str::<AttemptReservation>(row.reservation_json)
        .map_err(|_| corruption())?;
    reservation.validate().map_err(|_| corruption())?;

    let projected_fingerprint_complete = history_persisted_bool(row.workload_fingerprint_complete)?;
    let projected_pinned = history_persisted_bool(row.pinned)?;
    let reservation_task_id = reservation.task_id.as_ref().map(|value| value.as_str());
    let reservation_parent = reservation
        .identity
        .parent_attempt_id
        .as_ref()
        .map(|value| value.as_str());
    if expected_attempt.is_some_and(|expected| row.attempt_id != expected.as_str())
        || expected_task.is_some_and(|expected| row.task_id != Some(expected.as_str()))
        || reservation.identity.attempt_id.as_str() != row.attempt_id
        || reservation.identity.execution_id.as_str() != row.execution_id
        || reservation_parent != row.parent_attempt_id
        || i64::from(reservation.identity.ordinal) != row.ordinal
        || reservation_task_id != row.task_id
        || reservation.workflow != row.workflow
        || reservation.task_class != row.task_class
        || reservation.surface.as_str() != row.surface
        || reservation.policy != row.policy
        || reservation.workload_fingerprint != row.workload_fingerprint
        || reservation.workload_fingerprint_complete != projected_fingerprint_complete
        || reservation.started_ms != row.started_ms
        || reservation.pinned != projected_pinned
    {
        return Err(corruption());
    }

    if row.authority_attempt_id != Some(row.attempt_id)
        || row.authority_execution_id != Some(row.execution_id)
        || row.authority_ordinal != Some(row.ordinal)
        || row.authority_task_id != row.task_id
        || (row.authority_surface != Some(row.surface)
            && !(row.surface == "offline"
                && row.authority_surface == Some("served_task")
                && row.task_id == Some(row.execution_id)
                && row.ordinal == 0
                && row.parent_attempt_id.is_none()))
        || row.authority_history_disposition != Some(1)
    {
        return Err(corruption());
    }

    Ok(reservation)
}

fn validate_structured_history_coherence(
    id: &bridge_core::ids::AttemptId,
    evidence: &bridge_core::workflow_history::AttemptStructuredEvidenceV1,
    require_complete: bool,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::execution_policy::{
        ControlEventIdV1, FanOutPolicyNameV1, FanOutPolicyV1, FrozenWorkflowControlsV1,
        NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
    };
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    if evidence.reservation.reservation.identity.attempt_id != *id
        || (require_complete
            && evidence.node_terminals.len() != evidence.reservation.expected_node_count as usize)
    {
        return Err(LedgerError::new(R::Corruption));
    }
    let controls: FrozenWorkflowControlsV1 =
        serde_json::from_str(&evidence.reservation.controls_json)
            .map_err(|_| LedgerError::new(R::Corruption))?;
    let trigger = evidence
        .policy_trigger_json
        .as_deref()
        .map(|encoded| {
            PolicyTriggerV1::decode_canonical(encoded.as_bytes())
                .map_err(|_| LedgerError::new(R::Corruption))
        })
        .transpose()?;
    let mut trigger_mentions = 0_usize;
    let mut selected_terminal_valid = false;
    let mut qualifying_failure = false;
    let mut budget_stop = false;
    for persisted in &evidence.node_terminals {
        let admitted = evidence
            .reservation
            .node(&persisted.node)
            .ok_or_else(|| LedgerError::new(R::Corruption))?;
        if admitted.sorted_ordinal != persisted.sorted_ordinal {
            return Err(LedgerError::new(R::Corruption));
        }
        let terminal = NodeTerminalV1::decode_canonical(persisted.terminal_json.as_bytes())
            .map_err(|_| LedgerError::new(R::Corruption))?;
        budget_stop |= bridge_core::governance::is_budget_stop_terminal_v1(&terminal);
        qualifying_failure |= matches!(
            terminal.primary,
            NodePrimaryDispositionV1::Failed | NodePrimaryDispositionV1::TimedOut
        );
        if let Some(trigger_id) = terminal.policy_trigger_id.as_ref() {
            trigger_mentions = trigger_mentions.saturating_add(1);
            if let Some(trigger) = trigger.as_ref() {
                selected_terminal_valid |= trigger_id == &trigger.id
                    && trigger.node
                        == PolicyNodeRefV1::from_node_id(
                            persisted.sorted_ordinal,
                            persisted.node.as_str(),
                        )
                    && matches!(
                        terminal.primary,
                        NodePrimaryDispositionV1::Failed | NodePrimaryDispositionV1::TimedOut
                    );
            }
        }
    }
    match trigger {
        Some(trigger) => {
            let expected_grace = match controls.fan_out {
                FanOutPolicyV1::FixedGrace { grace_ms } => Some(grace_ms),
                FanOutPolicyV1::BoundedIndependent | FanOutPolicyV1::FailFast => None,
            };
            if matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent)
                || trigger.id != ControlEventIdV1::for_attempt(id, 0)
                || trigger.policy != FanOutPolicyNameV1::from(&controls.fan_out)
                || trigger.grace_ms != expected_grace
                || trigger_mentions != 1
                || !selected_terminal_valid
            {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        None => {
            if trigger_mentions != 0
                || (require_complete
                    && qualifying_failure
                    && !budget_stop
                    && !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent))
            {
                return Err(LedgerError::new(R::Corruption));
            }
        }
    }
    Ok(())
}

fn structured_history_node_counts(
    evidence: &bridge_core::workflow_history::AttemptStructuredEvidenceV1,
) -> Result<bridge_core::workflow_history::NodeCounts, bridge_core::workflow_history::LedgerError> {
    use bridge_core::execution_policy::{
        NodeCleanupDispositionV1 as Cleanup, NodePrimaryDispositionV1 as Primary, NodeTerminalV1,
    };
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R, NodeCounts};

    let mut counts = NodeCounts::default();
    for persisted in &evidence.node_terminals {
        let terminal = NodeTerminalV1::decode_canonical(persisted.terminal_json.as_bytes())
            .map_err(|_| LedgerError::new(R::Corruption))?;
        let counter = match terminal.primary {
            Primary::Completed => Some(&mut counts.completed),
            Primary::Failed | Primary::TimedOut => Some(&mut counts.failed),
            Primary::CanceledWorkflow | Primary::CanceledPolicy | Primary::CanceledNode => {
                Some(&mut counts.canceled)
            }
            Primary::SkippedDependency | Primary::NotStartedPolicy | Primary::InterruptedLegacy => {
                None
            }
            Primary::Deadline => return Err(LedgerError::new(R::Corruption)),
        };
        if let Some(counter) = counter {
            *counter = counter
                .checked_add(1)
                .ok_or_else(|| LedgerError::new(R::Corruption))?;
        }
        if matches!(
            terminal.cleanup.disposition,
            Cleanup::Failed | Cleanup::UnknownLegacy
        ) {
            counts.cleanup_partial = counts
                .cleanup_partial
                .checked_add(1)
                .ok_or_else(|| LedgerError::new(R::Corruption))?;
        }
    }
    Ok(counts)
}

fn load_structured_history_evidence(
    conn: &rusqlite::Connection,
    id: &bridge_core::ids::AttemptId,
) -> Result<
    Option<bridge_core::workflow_history::AttemptStructuredEvidenceV1>,
    bridge_core::workflow_history::LedgerError,
> {
    use bridge_core::workflow_history::{
        AttemptReservationV2, AttemptStructuredEvidenceV1, HistoryNodeTerminalV1, LedgerError,
        LedgerUnavailableReason as R, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
    };

    let persisted: Option<PersistedStructuredHistoryRowV1> = conn
        .query_row(
            "SELECT evidence_schema_version, reservation_json,
                    structured_reservation_json, controls_json, controls_fingerprint,
                    expected_node_count, policy_trigger_json
             FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(|error| {
            if sqlite_persisted_value_is_invalid(&error) {
                LedgerError::new(R::Corruption)
            } else {
                history_error(&error)
            }
        })?;
    let Some((
        schema_version,
        reservation_json,
        structured_json,
        controls_json,
        controls_fingerprint,
        expected_node_count,
        policy_trigger_json,
    )) = persisted
    else {
        return Ok(None);
    };
    let node_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_node_terminals WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| history_error(&error))?;
    if schema_version == 0 {
        if structured_json.is_some()
            || controls_json.is_some()
            || controls_fingerprint.is_some()
            || expected_node_count.is_some()
            || policy_trigger_json.is_some()
            || node_count != 0
        {
            return Err(LedgerError::new(R::Corruption));
        }
        return Ok(None);
    }
    if schema_version != i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1) {
        return Err(LedgerError::new(R::Corruption));
    }
    let structured_json = structured_json.ok_or_else(|| LedgerError::new(R::Corruption))?;
    let structured: AttemptReservationV2 =
        serde_json::from_str(&structured_json).map_err(|_| LedgerError::new(R::Corruption))?;
    structured
        .validate()
        .map_err(|_| LedgerError::new(R::Corruption))?;
    let canonical_structured =
        serde_json::to_string(&structured).map_err(|_| LedgerError::new(R::Corruption))?;
    let canonical_reservation = serde_json::to_string(&structured.reservation)
        .map_err(|_| LedgerError::new(R::Corruption))?;
    if canonical_structured != structured_json
        || canonical_reservation != reservation_json
        || controls_json.as_deref() != Some(structured.controls_json.as_str())
        || controls_fingerprint.as_deref() != Some(structured.controls_fingerprint.as_str())
        || expected_node_count != Some(i64::from(structured.expected_node_count))
        || structured.reservation.identity.attempt_id != *id
        || node_count != i64::from(structured.expected_node_count)
    {
        return Err(LedgerError::new(R::Corruption));
    }

    let rows = {
        let mut statement = conn
            .prepare(
                "SELECT node_id, terminal_json, terminal_reserve
                 FROM workflow_attempt_node_terminals
                 WHERE attempt_id=?1 ORDER BY node_id",
            )
            .map_err(|error| history_error(&error))?;
        let rows = statement
            .query_map(rusqlite::params![id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|error| history_error(&error))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|error| {
            if sqlite_persisted_value_is_invalid(&error) {
                LedgerError::new(R::Corruption)
            } else {
                history_error(&error)
            }
        })?
    };
    if rows.len() != structured.nodes.len() {
        return Err(LedgerError::new(R::Corruption));
    }
    let placeholder = bridge_core::workflow_history::node_terminal_placeholder_v1();
    let mut node_terminals = Vec::with_capacity(rows.len());
    for (persisted, admitted) in rows.into_iter().zip(&structured.nodes) {
        let (node, terminal_json, terminal_reserve) = persisted;
        if node != admitted.node.as_str()
            || terminal_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_TERMINAL_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
        {
            return Err(LedgerError::new(R::Corruption));
        }
        if terminal_json == placeholder {
            continue;
        }
        bridge_core::execution_policy::NodeTerminalV1::decode_canonical(terminal_json.as_bytes())
            .map_err(|_| LedgerError::new(R::Corruption))?;
        node_terminals.push(HistoryNodeTerminalV1 {
            node: admitted.node.clone(),
            sorted_ordinal: admitted.sorted_ordinal,
            terminal_json,
        });
    }
    let evidence = AttemptStructuredEvidenceV1 {
        reservation: structured,
        node_terminals,
        policy_trigger_json,
    };
    validate_structured_history_coherence(id, &evidence, false)?;
    Ok(Some(evidence))
}

fn load_structured_history_evidence_v3(
    conn: &rusqlite::Connection,
    id: &bridge_core::ids::AttemptId,
) -> Result<
    Option<bridge_core::workflow_history::AttemptStructuredEvidenceV3>,
    bridge_core::workflow_history::LedgerError,
> {
    use bridge_core::workflow_history::{
        AttemptReservationV3, AttemptStructuredEvidenceV3, HistoryNodeTerminalV3, LedgerError,
        LedgerUnavailableReason as R, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
    };

    let persisted: Option<PersistedStructuredHistoryRowV3> = conn
        .query_row(
            "SELECT evidence_schema_version, reservation_json,
                    structured_reservation_json, controls_json, controls_fingerprint,
                    expected_node_count
             FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(|error| {
            if sqlite_persisted_value_is_invalid(&error) {
                LedgerError::new(R::Corruption)
            } else {
                history_error(&error)
            }
        })?;
    let Some((
        schema_version,
        reservation_json,
        structured_json,
        controls_json,
        controls_fingerprint,
        expected_node_count,
    )) = persisted
    else {
        return Ok(None);
    };
    if schema_version == 0 || schema_version == 1 {
        return Ok(None);
    }
    if schema_version != i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3) {
        return Err(LedgerError::new(R::Corruption));
    }
    let structured_json = structured_json.ok_or_else(|| LedgerError::new(R::Corruption))?;
    let structured: AttemptReservationV3 =
        serde_json::from_str(&structured_json).map_err(|_| LedgerError::new(R::Corruption))?;
    structured
        .validate()
        .map_err(|_| LedgerError::new(R::Corruption))?;
    let canonical_structured =
        serde_json::to_string(&structured).map_err(|_| LedgerError::new(R::Corruption))?;
    let canonical_reservation = serde_json::to_string(&structured.reservation)
        .map_err(|_| LedgerError::new(R::Corruption))?;
    if canonical_structured != structured_json
        || canonical_reservation != reservation_json
        || controls_json.as_deref() != Some(structured.controls_json.as_str())
        || controls_fingerprint.as_deref() != Some(structured.controls_fingerprint.as_str())
        || expected_node_count != Some(i64::from(structured.expected_node_count))
        || structured.reservation.identity.attempt_id != *id
    {
        return Err(LedgerError::new(R::Corruption));
    }

    let primary_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_node_primaries_v3 WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| history_error(&error))?;
    let cleanup_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_node_cleanups_v2 WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| history_error(&error))?;
    if primary_count != i64::from(structured.expected_node_count)
        || cleanup_count != i64::from(structured.expected_node_count)
    {
        return Err(LedgerError::new(R::Corruption));
    }

    let rows = {
        let mut statement = conn
            .prepare(
                "SELECT p.node_id, p.primary_json, p.primary_reserve,
                        c.cleanup_json, c.cleanup_reserve
                 FROM workflow_attempt_node_primaries_v3 p
                 JOIN workflow_attempt_node_cleanups_v2 c
                   ON c.attempt_id=p.attempt_id AND c.node_id=p.node_id
                 WHERE p.attempt_id=?1 ORDER BY p.node_id",
            )
            .map_err(|error| history_error(&error))?;
        let rows = statement
            .query_map(rusqlite::params![id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(|error| history_error(&error))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|error| {
            if sqlite_persisted_value_is_invalid(&error) {
                LedgerError::new(R::Corruption)
            } else {
                history_error(&error)
            }
        })?
    };
    if rows.len() != structured.nodes.len() {
        return Err(LedgerError::new(R::Corruption));
    }
    let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
    let mut node_terminals = Vec::new();
    for (persisted, admitted) in rows.into_iter().zip(&structured.nodes) {
        let (node, primary_json, primary_reserve, cleanup_json, cleanup_reserve) = persisted;
        if node != admitted.node.as_str()
            || primary_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_PRIMARY_RECORD_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
            || cleanup_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_CLEANUP_RECORD_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
        {
            return Err(LedgerError::new(R::Corruption));
        }
        let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
            cleanup_json.as_bytes(),
        )
        .map_err(|_| LedgerError::new(R::Corruption))?;
        cleanup
            .validate_for_attempt(id, &admitted.resource_flight_id)
            .map_err(|_| LedgerError::new(R::Corruption))?;
        if primary_json == placeholder {
            continue;
        }
        bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
            primary_json.as_bytes(),
        )
        .map_err(|_| LedgerError::new(R::Corruption))?;
        node_terminals.push(HistoryNodeTerminalV3 {
            node: admitted.node.clone(),
            sorted_ordinal: admitted.sorted_ordinal,
            primary_json,
            cleanup_json,
        });
    }
    Ok(Some(AttemptStructuredEvidenceV3 {
        reservation: structured,
        node_terminals,
    }))
}

#[derive(Clone, Copy)]
struct ConfiguredV2Admission {
    before: crate::history_accounting::MeasuredHistoryPagesV2,
    regime: crate::history_accounting::JournalRegimeV2,
    prior_wal_epoch: u64,
    wal_reset_proven: bool,
    migrated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfiguredV2TicketKey {
    attempt_id: String,
    kind: crate::history_accounting::MutationKindV2,
    ordinal: u32,
}

impl ConfiguredV2TicketKey {
    fn attempt(
        attempt_id: &bridge_core::ids::AttemptId,
        kind: crate::history_accounting::MutationKindV2,
        ordinal: u32,
    ) -> Self {
        Self {
            attempt_id: attempt_id.as_str().to_owned(),
            kind,
            ordinal,
        }
    }
}

#[derive(Clone)]
struct ConfiguredV2Mutation {
    before: crate::history_accounting::MeasuredHistoryPagesV2,
    regime: crate::history_accounting::JournalRegimeV2,
    prior_wal_epoch: u64,
    wal_reset_proven: bool,
    observed: Vec<(ConfiguredV2TicketKey, i64)>,
}

impl ConfiguredV2Mutation {
    fn all_reserved(&self) -> bool {
        self.observed
            .iter()
            .all(|(_, state)| *state == crate::history_accounting::TICKET_STATE_RESERVED)
    }
}

impl SqliteStore {
    fn with_serialized_history_write<T>(
        &self,
        operation: impl FnOnce(
            &mut rusqlite::Connection,
            bool,
        ) -> Result<T, bridge_core::workflow_history::LedgerError>,
    ) -> Result<T, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let mut conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let mut guard = ConfiguredHistoryWriteGuard::begin(
            &mut conn,
            self.history_allocation_kind,
            self.configured_history_quarantined.clone(),
        )?;
        let reset_proven = guard.wal_reset_proven();
        let result = operation(guard.connection(), reset_proven);
        let restoration = guard.restore();
        match (result, restoration) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    fn begin_configured_v2_mutation(
        &self,
        tx: &rusqlite::Transaction<'_>,
        keys: Vec<ConfiguredV2TicketKey>,
        wal_reset_proven: bool,
    ) -> Result<Option<ConfiguredV2Mutation>, bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(None);
        }
        if validate_history_allocation_schema(tx).map_err(|error| schema_migration_error(&error))?
            != HistoryAccountingSchema::V2
        {
            return Ok(None);
        }
        accounting::validate_auto_vacuum(tx)?;
        accounting::validate_only_main_writable_database(tx)?;
        let regime = accounting::journal_regime(tx)?;
        validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
            .map_err(|error| schema_migration_error(&error))?;
        let allocation =
            accounting::read_allocation_v2(tx)?.ok_or_else(|| LedgerError::new(R::Corruption))?;
        let before = accounting::measure_history_pages(tx)?;
        let tickets = accounting::read_mutation_tickets(tx)?;
        let mut observed = Vec::with_capacity(keys.len());
        for key in keys {
            let ticket = tickets
                .iter()
                .find(|ticket| {
                    ticket.attempt_id == key.attempt_id
                        && ticket.kind == key.kind
                        && ticket.ordinal == key.ordinal
                })
                .ok_or_else(|| LedgerError::new(R::Corruption))?;
            observed.push((key, ticket.state));
        }
        Ok(Some(ConfiguredV2Mutation {
            before,
            regime,
            prior_wal_epoch: allocation.wal_epoch,
            observed,
            wal_reset_proven,
        }))
    }

    fn begin_configured_v2_dynamic_mutation(
        &self,
        tx: &rusqlite::Transaction<'_>,
        kind: crate::history_accounting::MutationKindV2,
        wal_reset_proven: bool,
    ) -> Result<Option<ConfiguredV2Mutation>, bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(None);
        }
        if validate_history_allocation_schema(tx).map_err(|error| schema_migration_error(&error))?
            != HistoryAccountingSchema::V2
        {
            return Ok(None);
        }
        accounting::validate_auto_vacuum(tx)?;
        accounting::validate_only_main_writable_database(tx)?;
        let regime = accounting::journal_regime(tx)?;
        validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
            .map_err(|error| schema_migration_error(&error))?;
        let allocation =
            accounting::read_allocation_v2(tx)?.ok_or_else(|| LedgerError::new(R::Corruption))?;
        let before = accounting::measure_history_pages(tx)?;
        let next_ordinal: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(ordinal), -1) + 1
                 FROM workflow_history_mutation_reserve
                 WHERE attempt_id=?1 AND mutation_kind=?2",
                rusqlite::params![accounting::OPERATOR_TICKET_OWNER, kind.code()],
                |row| row.get(0),
            )
            .map_err(|error| history_error(&error))?;
        let ordinal =
            u32::try_from(next_ordinal).map_err(|_| LedgerError::new(R::CapacityProtected))?;
        let zero = accounting::encode_u64(0);
        let inserted = tx
            .execute(
                "INSERT INTO workflow_history_mutation_reserve(
                     attempt_id, mutation_kind, ordinal, reserve, state)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    accounting::OPERATOR_TICKET_OWNER,
                    kind.code(),
                    next_ordinal,
                    zero.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        if inserted != 1 {
            return Err(LedgerError::new(R::Corruption));
        }

        let measured = accounting::measure_history_pages(tx)?;
        let maximum_post = before
            .pages
            .checked_mul(2)
            .and_then(|value| value.checked_add(2))
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        if measured.page_size != before.page_size || measured.pages > maximum_post {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        let future =
            accounting::future_mutation_reserve(regime, measured.pages, measured.page_size)?;
        let future_blob = accounting::encode_u64(future);
        tx.execute(
            "UPDATE workflow_history_mutation_reserve SET reserve=?1 WHERE state=?2",
            rusqlite::params![future_blob.as_slice(), accounting::TICKET_STATE_RESERVED],
        )
        .map_err(|error| history_error(&error))?;
        if accounting::measure_history_pages(tx)? != measured {
            return Err(LedgerError::new(R::Corruption));
        }
        if wal_reset_proven {
            tx.execute(
                "UPDATE workflow_history_mutation_reserve SET state=?2 WHERE state=?1",
                rusqlite::params![
                    accounting::TICKET_STATE_WAL_DEBT,
                    accounting::TICKET_STATE_RETIRED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        }
        let tickets = accounting::read_mutation_tickets(tx)?;
        let components = accounting::ticket_components(regime, &tickets)?;
        let transient = if regime == accounting::JournalRegimeV2::Rollback {
            components.transient_journal_reserve_bytes.max(future)
        } else {
            components.transient_journal_reserve_bytes
        };
        let live_charge = measured
            .bytes
            .checked_add(components.future_wal_reserve_bytes)
            .and_then(|value| value.checked_add(components.wal_debt_bytes))
            .and_then(|value| value.checked_add(components.maintenance_reserve_bytes))
            .and_then(|value| value.checked_add(transient))
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        if live_charge > bridge_core::workflow_history::MAX_CHARGED_BYTES {
            return Err(LedgerError::new(R::CapacityProtected));
        }

        Ok(Some(ConfiguredV2Mutation {
            before,
            regime,
            prior_wal_epoch: allocation.wal_epoch,
            wal_reset_proven,
            observed: vec![(
                ConfiguredV2TicketKey {
                    attempt_id: accounting::OPERATOR_TICKET_OWNER.to_owned(),
                    kind,
                    ordinal,
                },
                accounting::TICKET_STATE_RESERVED,
            )],
        }))
    }

    fn retain_one_configured_v2_attempt(
        &self,
        tx: &rusqlite::Transaction<'_>,
        victim: &bridge_core::ids::AttemptId,
        wal_reset_proven: bool,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let maintenance: Vec<_> = accounting::read_mutation_tickets(tx)?
            .into_iter()
            .filter(|ticket| {
                ticket.attempt_id == accounting::MAINTENANCE_TICKET_OWNER
                    && ticket.kind == accounting::MutationKindV2::Retention
                    && ticket.state == accounting::TICKET_STATE_RESERVED
            })
            .collect();
        if maintenance.len() != 1 {
            return Err(LedgerError::new(R::Corruption));
        }
        let current = &maintenance[0];
        let current_key = ConfiguredV2TicketKey {
            attempt_id: accounting::MAINTENANCE_TICKET_OWNER.to_owned(),
            kind: accounting::MutationKindV2::Retention,
            ordinal: current.ordinal,
        };
        let mutation =
            self.begin_configured_v2_mutation(tx, vec![current_key.clone()], wal_reset_proven)?;
        let mutation = mutation.ok_or_else(|| LedgerError::new(R::Corruption))?;
        if !mutation.all_reserved() {
            return Err(LedgerError::new(R::Corruption));
        }

        let victim_tickets = accounting::read_mutation_tickets(tx)?
            .into_iter()
            .filter(|ticket| ticket.attempt_id == victim.as_str())
            .collect::<Vec<_>>();
        if victim_tickets.is_empty() {
            let schema_version: Option<i64> = tx
                .query_row(
                    "SELECT evidence_schema_version FROM workflow_attempt_summaries
                     WHERE attempt_id=?1",
                    rusqlite::params![victim.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| history_attempt_read_error(&error))?;
            // A V1 survivor migrated into the V2 allocation predates mutation
            // tickets. Only that coherent legacy shape may be reclaimed with
            // an empty ticket set; structured or absent victims remain corrupt.
            if schema_version != Some(0) || load_structured_history_evidence(tx, victim)?.is_some()
            {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        let carried_debt =
            if mutation.regime == accounting::JournalRegimeV2::Wal && !wal_reset_proven {
                victim_tickets
                    .iter()
                    .filter(|ticket| ticket.state == accounting::TICKET_STATE_WAL_DEBT)
                    .try_fold(0_u64, |total, ticket| {
                        total
                            .checked_add(ticket.reserve)
                            .ok_or_else(|| LedgerError::new(R::CapacityProtected))
                    })?
            } else {
                0
            };
        let retained_debt = current
            .reserve
            .checked_add(carried_debt)
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        let retained_debt_blob = accounting::encode_u64(retained_debt);
        let changed = tx
            .execute(
                "UPDATE workflow_history_mutation_reserve SET reserve=?4
                 WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3
                   AND state=?5",
                rusqlite::params![
                    accounting::MAINTENANCE_TICKET_OWNER,
                    accounting::MutationKindV2::Retention.code(),
                    i64::from(current.ordinal),
                    retained_debt_blob.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        if changed != 1 {
            return Err(LedgerError::new(R::Corruption));
        }

        let deleted_tickets = tx
            .execute(
                "DELETE FROM workflow_history_mutation_reserve WHERE attempt_id=?1",
                rusqlite::params![victim.as_str()],
            )
            .map_err(|error| history_error(&error))?;
        if deleted_tickets != victim_tickets.len() {
            return Err(LedgerError::new(R::Corruption));
        }
        let deleted = tx
            .execute(
                "DELETE FROM workflow_attempt_summaries
                 WHERE attempt_id=?1 AND status='terminal' AND pinned=0
                   AND cleanup_pending=0",
                rusqlite::params![victim.as_str()],
            )
            .map_err(|error| history_error(&error))?;
        if deleted != 1 {
            return Err(LedgerError::new(R::Corruption));
        }

        let next_ordinal = current
            .ordinal
            .checked_add(1)
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        let zero = accounting::encode_u64(0);
        let inserted = tx
            .execute(
                "INSERT INTO workflow_history_mutation_reserve(
                     attempt_id, mutation_kind, ordinal, reserve, state)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    accounting::MAINTENANCE_TICKET_OWNER,
                    accounting::MutationKindV2::Retention.code(),
                    i64::from(next_ordinal),
                    zero.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        if inserted != 1 {
            return Err(LedgerError::new(R::Corruption));
        }
        self.finish_configured_v2_mutation(tx, Some(mutation), &[])
    }

    fn finish_configured_v2_mutation(
        &self,
        tx: &rusqlite::Transaction<'_>,
        mutation: Option<ConfiguredV2Mutation>,
        retire: &[ConfiguredV2TicketKey],
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let Some(mutation) = mutation else {
            return Ok(());
        };
        if !mutation.all_reserved() {
            return Err(LedgerError::new(R::Corruption));
        }
        let measured = accounting::measure_history_pages(tx)?;
        let maximum_post = mutation
            .before
            .pages
            .checked_mul(2)
            .and_then(|value| value.checked_add(2))
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        if measured.page_size != mutation.before.page_size || measured.pages > maximum_post {
            return Err(LedgerError::new(R::CapacityProtected));
        }

        if mutation.wal_reset_proven {
            tx.execute(
                "UPDATE workflow_history_mutation_reserve SET state=?2 WHERE state=?1",
                rusqlite::params![
                    accounting::TICKET_STATE_WAL_DEBT,
                    accounting::TICKET_STATE_RETIRED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        }

        let consumed_state = match mutation.regime {
            accounting::JournalRegimeV2::Wal => accounting::TICKET_STATE_WAL_DEBT,
            accounting::JournalRegimeV2::Rollback => accounting::TICKET_STATE_RETIRED,
        };
        for (key, _) in &mutation.observed {
            let changed = tx
                .execute(
                    "UPDATE workflow_history_mutation_reserve SET state=?5
                     WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3
                       AND state=?4",
                    rusqlite::params![
                        key.attempt_id,
                        key.kind.code(),
                        i64::from(key.ordinal),
                        accounting::TICKET_STATE_RESERVED,
                        consumed_state,
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        for key in retire {
            let changed = tx
                .execute(
                    "UPDATE workflow_history_mutation_reserve SET state=?5
                     WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3
                       AND state=?4",
                    rusqlite::params![
                        key.attempt_id,
                        key.kind.code(),
                        i64::from(key.ordinal),
                        accounting::TICKET_STATE_RESERVED,
                        accounting::TICKET_STATE_RETIRED,
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                let state: Option<i64> = tx
                    .query_row(
                        "SELECT state FROM workflow_history_mutation_reserve
                         WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3",
                        rusqlite::params![key.attempt_id, key.kind.code(), i64::from(key.ordinal),],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| history_error(&error))?;
                if !matches!(
                    state,
                    Some(accounting::TICKET_STATE_WAL_DEBT | accounting::TICKET_STATE_RETIRED)
                ) {
                    return Err(LedgerError::new(R::Corruption));
                }
            }
        }

        let future = accounting::future_mutation_reserve(
            mutation.regime,
            measured.pages,
            measured.page_size,
        )?;
        let future_blob = accounting::encode_u64(future);
        tx.execute(
            "UPDATE workflow_history_mutation_reserve
             SET reserve=?1 WHERE state=?2",
            rusqlite::params![future_blob.as_slice(), accounting::TICKET_STATE_RESERVED],
        )
        .map_err(|error| history_error(&error))?;
        let measured_after_values = accounting::measure_history_pages(tx)?;
        if measured_after_values != measured {
            return Err(LedgerError::new(R::Corruption));
        }

        let tickets = accounting::read_mutation_tickets(tx)?;
        let components = accounting::ticket_components(mutation.regime, &tickets)?;
        let (slots, terminals): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*),
                        SUM(CASE WHEN status='terminal' THEN 1 ELSE 0 END)
                 FROM workflow_attempt_summaries",
                [],
                |row| Ok((row.get(0)?, row.get::<_, Option<i64>>(1)?.unwrap_or(0))),
            )
            .map_err(|error| history_error(&error))?;
        let mut allocation = accounting::AllocationV2 {
            allocation_kind: accounting::ALLOCATION_KIND_CONFIGURED,
            allocation_state: accounting::ALLOCATION_STATE_READY,
            history_page_bytes: measured.bytes,
            future_wal_reserve_bytes: components.future_wal_reserve_bytes,
            wal_debt_bytes: components.wal_debt_bytes,
            maintenance_reserve_bytes: components.maintenance_reserve_bytes,
            transient_journal_reserve_bytes: components.transient_journal_reserve_bytes,
            charged_bytes: 0,
            slots_used: u64::try_from(slots).map_err(|_| LedgerError::new(R::Corruption))?,
            terminal_rows: u64::try_from(terminals).map_err(|_| LedgerError::new(R::Corruption))?,
            wal_epoch: mutation
                .prior_wal_epoch
                .checked_add(u64::from(
                    mutation.regime == accounting::JournalRegimeV2::Wal,
                ))
                .ok_or_else(|| LedgerError::new(R::CapacityProtected))?,
        };
        allocation.charged_bytes = allocation.checked_charge()?;
        if allocation.charged_bytes > bridge_core::workflow_history::MAX_CHARGED_BYTES {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        if mutation.regime == accounting::JournalRegimeV2::Rollback {
            let live_transient = components.transient_journal_reserve_bytes.max(future);
            let live_charge = measured
                .bytes
                .checked_add(components.future_wal_reserve_bytes)
                .and_then(|value| value.checked_add(components.wal_debt_bytes))
                .and_then(|value| value.checked_add(components.maintenance_reserve_bytes))
                .and_then(|value| value.checked_add(live_transient))
                .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
            if live_charge > bridge_core::workflow_history::MAX_CHARGED_BYTES {
                return Err(LedgerError::new(R::CapacityProtected));
            }
        }
        allocation.validate_shape(mutation.regime)?;
        accounting::write_allocation_v2(tx, &allocation)?;
        validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
            .map_err(|error| schema_migration_error(&error))?;
        Ok(())
    }

    fn begin_configured_v2_admission(
        &self,
        tx: &rusqlite::Transaction<'_>,
        wal_reset_proven: bool,
    ) -> Result<Option<ConfiguredV2Admission>, bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(None);
        }
        note_configured_v2_admission_phase("begin_preflight");
        accounting::validate_auto_vacuum(tx)?;
        accounting::validate_only_main_writable_database(tx)?;
        let regime = accounting::journal_regime(tx)?;
        let schema = validate_history_allocation_schema(tx)
            .map_err(|error| schema_migration_error(&error))?;
        note_configured_v2_admission_phase("begin_measure_before");
        let before = accounting::measure_history_pages(tx)?;
        let (prior_wal_epoch, migrated) = match schema {
            HistoryAccountingSchema::V2 => {
                note_configured_v2_admission_phase("begin_validate_existing_v2");
                validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
                    .map_err(|error| schema_migration_error(&error))?;
                let epoch = accounting::read_allocation_v2(tx)?
                    .ok_or_else(|| LedgerError::new(R::Corruption))?
                    .wal_epoch;
                (epoch, false)
            }
            HistoryAccountingSchema::V1 => {
                note_configured_v2_admission_phase("begin_transition_v1");
                let active: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='active'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|error| history_error(&error))?;
                let tickets: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM workflow_history_mutation_reserve",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|error| history_error(&error))?;
                if active != 0 || tickets != 0 {
                    return Err(LedgerError::new(R::Migration));
                }
                tx.execute_batch(&format!(
                    "ALTER TABLE workflow_history_allocation
                         RENAME TO workflow_history_allocation_v1;
                     {};
                     DROP TABLE workflow_history_allocation_v1;",
                    accounting::CANONICAL_HISTORY_ALLOCATION_V2_DDL,
                ))
                .map_err(|error| history_error(&error))?;
                let zero = accounting::encode_u64(0);
                let inserted = tx
                    .execute(
                        "INSERT INTO workflow_history_allocation(
                             singleton, allocation_kind, allocation_state, accounting_version,
                             history_page_bytes, future_wal_reserve_bytes, wal_debt_bytes,
                             maintenance_reserve_bytes, transient_journal_reserve_bytes,
                             charged_bytes, slots_used, terminal_rows, wal_epoch)
                         VALUES(1, ?1, ?2, 2, ?3, ?3, ?3, ?3, ?3, ?3, ?3, ?3, ?3)",
                        rusqlite::params![
                            accounting::ALLOCATION_KIND_CONFIGURED,
                            accounting::ALLOCATION_STATE_MIGRATING,
                            zero.as_slice(),
                        ],
                    )
                    .map_err(|error| history_error(&error))?;
                if inserted != 1 {
                    return Err(LedgerError::new(R::Corruption));
                }
                (0, true)
            }
        };

        let zero = accounting::encode_u64(0);
        note_configured_v2_admission_phase("begin_maintenance_ticket");
        tx.execute(
            "INSERT INTO workflow_history_mutation_reserve(
                 attempt_id, mutation_kind, ordinal, reserve, state)
             VALUES(?1, ?2, 0, ?3, ?4)
             ON CONFLICT(attempt_id, mutation_kind, ordinal) DO NOTHING",
            rusqlite::params![
                accounting::MAINTENANCE_TICKET_OWNER,
                accounting::MutationKindV2::Retention.code(),
                zero.as_slice(),
                accounting::TICKET_STATE_RESERVED,
            ],
        )
        .map_err(|error| history_error(&error))?;
        if migrated {
            let changed = tx
                .execute(
                    "INSERT INTO workflow_history_mutation_reserve(
                         attempt_id, mutation_kind, ordinal, reserve, state)
                     VALUES(?1, ?2, 0, ?3, ?4)",
                    rusqlite::params![
                        accounting::OPERATOR_TICKET_OWNER,
                        accounting::MutationKindV2::Migration.code(),
                        zero.as_slice(),
                        accounting::TICKET_STATE_RESERVED,
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        Ok(Some(ConfiguredV2Admission {
            before,
            regime,
            prior_wal_epoch,
            wal_reset_proven,
            migrated,
        }))
    }

    fn materialize_configured_v2_tickets(
        &self,
        tx: &rusqlite::Transaction<'_>,
        structured: &bridge_core::workflow_history::AttemptReservationV2,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::execution_policy::{FanOutPolicyV1, FrozenWorkflowControlsV1};
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(());
        }
        note_configured_v2_admission_phase("materialize_ticket_roster");
        let controls: FrozenWorkflowControlsV1 = serde_json::from_str(&structured.controls_json)
            .map_err(|_| LedgerError::new(R::Schema))?;
        let zero = accounting::encode_u64(0);
        let attempt = structured.reservation.identity.attempt_id.as_str();
        let mut insert = tx
            .prepare(
                "INSERT INTO workflow_history_mutation_reserve(
                     attempt_id, mutation_kind, ordinal, reserve, state)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(|error| history_error(&error))?;
        let mut add = |kind: accounting::MutationKindV2,
                       ordinal: u32|
         -> Result<(), bridge_core::workflow_history::LedgerError> {
            let changed = insert
                .execute(rusqlite::params![
                    attempt,
                    kind.code(),
                    i64::from(ordinal),
                    zero.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ])
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
            Ok(())
        };
        for kind in [
            accounting::MutationKindV2::Admission,
            accounting::MutationKindV2::PromptAcceptance,
            accounting::MutationKindV2::AttemptTerminal,
            accounting::MutationKindV2::CleanupSettlement,
            accounting::MutationKindV2::FinalActivity,
            accounting::MutationKindV2::BootReconciliation,
        ] {
            add(kind, 0)?;
        }
        if !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent) {
            add(accounting::MutationKindV2::TriggerBarrier, 0)?;
        }
        for node in &structured.nodes {
            add(
                accounting::MutationKindV2::NodeTerminal,
                node.sorted_ordinal,
            )?;
        }
        Ok(())
    }

    fn materialize_configured_v3_tickets(
        &self,
        tx: &rusqlite::Transaction<'_>,
        structured: &bridge_core::workflow_history::AttemptReservationV3,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::execution_policy::{FanOutPolicyV1, FrozenWorkflowControlsV1};
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(());
        }
        note_configured_v2_admission_phase("materialize_v3_ticket_roster");
        let controls: FrozenWorkflowControlsV1 = serde_json::from_str(&structured.controls_json)
            .map_err(|_| LedgerError::new(R::Schema))?;
        let zero = accounting::encode_u64(0);
        let attempt = structured.reservation.identity.attempt_id.as_str();
        let mut insert = tx
            .prepare(
                "INSERT INTO workflow_history_mutation_reserve(
                     attempt_id, mutation_kind, ordinal, reserve, state)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(|error| history_error(&error))?;
        let mut add = |kind: accounting::MutationKindV2,
                       ordinal: u32|
         -> Result<(), bridge_core::workflow_history::LedgerError> {
            let changed = insert
                .execute(rusqlite::params![
                    attempt,
                    kind.code(),
                    i64::from(ordinal),
                    zero.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ])
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
            Ok(())
        };
        for kind in [
            accounting::MutationKindV2::Admission,
            accounting::MutationKindV2::PromptAcceptance,
            accounting::MutationKindV2::AttemptTerminal,
            accounting::MutationKindV2::FinalActivity,
            accounting::MutationKindV2::BootReconciliation,
        ] {
            add(kind, 0)?;
        }
        if !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent) {
            add(accounting::MutationKindV2::TriggerBarrier, 0)?;
        }
        for node in &structured.nodes {
            add(
                accounting::MutationKindV2::NodeTerminal,
                node.sorted_ordinal,
            )?;
            add(
                accounting::MutationKindV2::CleanupSettlement,
                node.sorted_ordinal,
            )?;
        }
        Ok(())
    }

    fn finish_configured_v2_admission(
        &self,
        tx: &rusqlite::Transaction<'_>,
        structured: &bridge_core::workflow_history::AttemptReservationV2,
        admission: Option<ConfiguredV2Admission>,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let Some(admission) = admission else {
            return Ok(());
        };
        note_configured_v2_admission_phase("finish_measure");
        let measured = accounting::measure_history_pages(tx)?;
        if measured.page_size != admission.before.page_size {
            return Err(LedgerError::new(R::Corruption));
        }
        let future = accounting::future_mutation_reserve(
            admission.regime,
            measured.pages,
            measured.page_size,
        )?;
        let future_blob = accounting::encode_u64(future);
        note_configured_v2_admission_phase("finish_rebase_tickets");
        tx.execute(
            "UPDATE workflow_history_mutation_reserve
             SET reserve=?1 WHERE state=?2",
            rusqlite::params![future_blob.as_slice(), accounting::TICKET_STATE_RESERVED],
        )
        .map_err(|error| history_error(&error))?;

        let admission_reserve = accounting::admission_reserve(
            admission.regime,
            admission.before.pages,
            measured.pages,
            measured.page_size,
        )?;
        let admission_blob = accounting::encode_u64(admission_reserve);
        let consumed_state = match admission.regime {
            accounting::JournalRegimeV2::Wal => accounting::TICKET_STATE_WAL_DEBT,
            accounting::JournalRegimeV2::Rollback => accounting::TICKET_STATE_RETIRED,
        };
        if admission.wal_reset_proven {
            tx.execute(
                "UPDATE workflow_history_mutation_reserve SET state=?2 WHERE state=?1",
                rusqlite::params![
                    accounting::TICKET_STATE_WAL_DEBT,
                    accounting::TICKET_STATE_RETIRED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        }
        note_configured_v2_admission_phase("finish_consume_admission");
        let changed = tx
            .execute(
                "UPDATE workflow_history_mutation_reserve
                 SET reserve=?4, state=?5
                 WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=0
                   AND state=?3",
                rusqlite::params![
                    structured.reservation.identity.attempt_id.as_str(),
                    accounting::MutationKindV2::Admission.code(),
                    accounting::TICKET_STATE_RESERVED,
                    admission_blob.as_slice(),
                    consumed_state,
                ],
            )
            .map_err(|error| history_error(&error))?;
        if changed != 1 {
            return Err(LedgerError::new(R::Corruption));
        }
        if admission.migrated {
            let changed = tx
                .execute(
                    "UPDATE workflow_history_mutation_reserve
                     SET reserve=?4, state=?5
                     WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=0
                       AND state=?3",
                    rusqlite::params![
                        accounting::OPERATOR_TICKET_OWNER,
                        accounting::MutationKindV2::Migration.code(),
                        accounting::TICKET_STATE_RESERVED,
                        admission_blob.as_slice(),
                        consumed_state,
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        note_configured_v2_admission_phase("finish_remeasure");
        let measured_after_values = accounting::measure_history_pages(tx)?;
        if measured_after_values != measured {
            return Err(LedgerError::new(R::Corruption));
        }
        note_configured_v2_admission_phase("finish_ticket_components");
        let tickets = accounting::read_mutation_tickets(tx)?;
        let components = accounting::ticket_components(admission.regime, &tickets)?;
        let (slots, terminals): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*),
                        SUM(CASE WHEN status='terminal' THEN 1 ELSE 0 END)
                 FROM workflow_attempt_summaries",
                [],
                |row| Ok((row.get(0)?, row.get::<_, Option<i64>>(1)?.unwrap_or(0))),
            )
            .map_err(|error| history_error(&error))?;
        let mut allocation = accounting::AllocationV2 {
            allocation_kind: accounting::ALLOCATION_KIND_CONFIGURED,
            allocation_state: accounting::ALLOCATION_STATE_READY,
            history_page_bytes: measured.bytes,
            future_wal_reserve_bytes: components.future_wal_reserve_bytes,
            wal_debt_bytes: components.wal_debt_bytes,
            maintenance_reserve_bytes: components.maintenance_reserve_bytes,
            transient_journal_reserve_bytes: components.transient_journal_reserve_bytes,
            charged_bytes: 0,
            slots_used: u64::try_from(slots).map_err(|_| LedgerError::new(R::Corruption))?,
            terminal_rows: u64::try_from(terminals).map_err(|_| LedgerError::new(R::Corruption))?,
            wal_epoch: admission
                .prior_wal_epoch
                .checked_add(u64::from(
                    admission.regime == accounting::JournalRegimeV2::Wal,
                ))
                .ok_or_else(|| LedgerError::new(R::CapacityProtected))?,
        };
        allocation.charged_bytes = allocation.checked_charge()?;
        if allocation.charged_bytes > bridge_core::workflow_history::MAX_CHARGED_BYTES {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        if admission.regime == accounting::JournalRegimeV2::Rollback {
            let live_transient = components
                .transient_journal_reserve_bytes
                .max(admission_reserve);
            let live_charge = measured
                .bytes
                .checked_add(components.future_wal_reserve_bytes)
                .and_then(|value| value.checked_add(components.wal_debt_bytes))
                .and_then(|value| value.checked_add(components.maintenance_reserve_bytes))
                .and_then(|value| value.checked_add(live_transient))
                .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
            if live_charge > bridge_core::workflow_history::MAX_CHARGED_BYTES {
                return Err(LedgerError::new(R::CapacityProtected));
            }
        }
        allocation.validate_shape(admission.regime)?;
        note_configured_v2_admission_phase("finish_write_allocation");
        accounting::write_allocation_v2(tx, &allocation)?;
        note_configured_v2_admission_phase("finish_validate_allocation");
        validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
            .map_err(|error| schema_migration_error(&error))?;
        Ok(())
    }
}

impl SqliteStore {
    async fn reserve_history_internal(
        &self,
        row: &bridge_core::workflow_history::AttemptReservation,
        structured: Option<&bridge_core::workflow_history::AttemptReservationV2>,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, HISTORY_ATTACHMENT_CHARGE,
            MAX_CHARGED_BYTES, MAX_TERMINAL_JSON_BYTES, MAX_TERMINAL_ROWS,
            PERMANENT_IDENTITY_CHARGE, RESERVED_ROW_CHARGE, RETAINED_SUMMARY_CHARGE,
            RETENTION_DAYS,
        };
        row.validate()?;
        if structured.is_some_and(|structured| structured.reservation != *row) {
            return Err(LedgerError::new(R::Schema));
        }
        if let Some(structured) = structured {
            structured.validate()?;
        }
        let reservation_json =
            serde_json::to_string(row).map_err(|_| LedgerError::new(R::Schema))?;
        let structured_reservation_json = structured
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| LedgerError::new(R::Schema))?;
        let node_placeholder =
            structured.map(|_| bridge_core::workflow_history::node_terminal_placeholder_v1());
        let structured_payload_precheck = structured
            .map(|structured| {
                let fixed = structured_reservation_json
                    .as_ref()
                    .map_or(0_u64, |value| value.len() as u64)
                    .checked_add(structured.controls_json.len() as u64)
                    .and_then(|value| {
                        value.checked_add(structured.controls_fingerprint.len() as u64)
                    })
                    .ok_or_else(|| LedgerError::new(R::Schema))?;
                structured.nodes.iter().try_fold(fixed, |total, node| {
                    total
                        .checked_add(node.node.as_str().len() as u64)
                        .and_then(|value| {
                            value.checked_add(
                                bridge_core::execution_policy::MAX_NODE_TERMINAL_JSON_BYTES as u64,
                            )
                        })
                        .ok_or_else(|| LedgerError::new(R::Schema))
                })
            })
            .transpose()?
            .unwrap_or(0);
        let _admission_lease = self.acquire_history_admission_lease()?;
        #[cfg(test)]
        history_transaction_pause(
            self.history_path.as_deref(),
            HistoryTransactionPausePoint::Reserve,
        );
        self.checkpoint_and_verify_history_size()?;
        let lease_acquired = self.acquire_history_attempt_lease(&row.identity.attempt_id)?;
        enum ReservationTransaction {
            Admitted,
            Collected(bridge_core::ids::AttemptId),
        }
        let mut force_capacity_retention = false;
        let result = loop {
            let transaction_result = self.with_serialized_history_write(
                |conn, wal_reset_proven| -> Result<ReservationTransaction, LedgerError> {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| history_error(&e))?;
                let configured_accounting_schema =
                    if self.history_allocation_kind == Some(HistoryAllocationKind::Configured) {
                        Some(
                            validate_history_allocation_schema(&tx)
                                .map_err(|error| schema_migration_error(&error))?,
                        )
                    } else {
                        None
                    };
                if configured_accounting_schema == Some(HistoryAccountingSchema::V2)
                    && structured.is_none()
                {
                    return Err(LedgerError::new(R::UnsupportedConfiguration));
                }
                if matches!(
                    row.surface,
                    bridge_core::workflow_history::ExecutionSurface::ServedTask
                        | bridge_core::workflow_history::ExecutionSurface::DirectUnary
                        | bridge_core::workflow_history::ExecutionSurface::Mcp
                        | bridge_core::workflow_history::ExecutionSurface::Smoke
                ) && row.task_id.as_ref().map(|task| task.as_str())
                    != Some(row.identity.execution_id.as_str())
                {
                    return Err(LedgerError::new(R::Schema));
                }
                let admitted: Option<(String, i64, Option<String>, String, i64)> = tx
                    .query_row(
                        "SELECT execution_id, ordinal, task_id, owner_surface, history_disposition
                     FROM attempt_identities WHERE attempt_id=?1",
                        rusqlite::params![row.identity.attempt_id.as_str()],
                        |record| {
                            Ok((
                                record.get(0)?,
                                record.get(1)?,
                                record.get(2)?,
                                record.get(3)?,
                                record.get(4)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|error| history_error(&error))?;
                // Only a pre-admitted primary candidate task reuses task custody.
                // Ordinary offline reservations retain their independent admission.
                let served = row.surface == bridge_core::workflow_history::ExecutionSurface::ServedTask
                    || (row.surface == bridge_core::workflow_history::ExecutionSurface::Offline
                        && row.task_id.as_ref().map(|task| task.as_str()) == Some(row.identity.execution_id.as_str())
                        && row.identity.ordinal == 0 && row.identity.parent_attempt_id.is_none()
                        && admitted.as_ref().is_some_and(|(_, _, _, surface, _)| surface == "served_task"));
                if served {
                    let exact = admitted.as_ref().is_some_and(
                        |(execution, ordinal, task_id, owner_surface, history_disposition)| {
                            execution == row.identity.execution_id.as_str()
                                && *ordinal == i64::from(row.identity.ordinal)
                                && task_id.as_deref()
                                    == row.task_id.as_ref().map(|task| task.as_str())
                                && owner_surface == "served_task"
                                && *history_disposition == 0
                        },
                    );
                    if !exact {
                        return Err(LedgerError::new(R::Collision));
                    }
                } else {
                    let ordinal_owner: Option<String> = tx
                        .query_row(
                            "SELECT attempt_id FROM attempt_identities
                         WHERE execution_id=?1 AND ordinal=?2",
                            rusqlite::params![
                                row.identity.execution_id.as_str(),
                                i64::from(row.identity.ordinal)
                            ],
                            |record| record.get(0),
                        )
                        .optional()
                        .map_err(|error| history_error(&error))?;
                    if admitted.is_some() || ordinal_owner.is_some() {
                        return Err(LedgerError::new(R::Collision));
                    }
                }
                let retained_served_locator = if served {
                    let task = row
                        .task_id
                        .as_ref()
                        .ok_or_else(|| LedgerError::new(R::Corruption))?;
                    let locator_json: Option<String> = tx
                        .query_row(
                            "SELECT locator_json FROM task_attempt_locators WHERE task_id=?1",
                            rusqlite::params![task.as_str()],
                            |record| record.get(0),
                        )
                        .optional()
                        .map_err(|error| {
                            if sqlite_persisted_value_is_invalid(&error) {
                                LedgerError::new(R::Corruption)
                            } else {
                                history_error(&error)
                            }
                        })?;
                    match locator_json {
                        Some(locator_json) => {
                            let locator: bridge_core::task_store::TaskAttemptLocator =
                                serde_json::from_str(&locator_json)
                                    .map_err(|_| LedgerError::new(R::Corruption))?;
                            let (
                                admitted_execution,
                                admitted_ordinal,
                                admitted_task,
                                admitted_surface,
                                admitted_disposition,
                            ) = admitted
                                .as_ref()
                                .ok_or_else(|| LedgerError::new(R::Corruption))?;
                            if !locator.belongs_to(task)
                                || locator.identity.attempt_id != row.identity.attempt_id
                                || locator.identity.execution_id != row.identity.execution_id
                                || locator.identity.execution_id.as_str() != admitted_execution
                                || locator.identity.ordinal != row.identity.ordinal
                                || i64::from(locator.identity.ordinal) != *admitted_ordinal
                                || admitted_task.as_deref() != Some(task.as_str())
                                || admitted_surface != "served_task"
                                || *admitted_disposition != 0
                                || locator.telemetry_unavailable.is_some()
                            {
                                return Err(LedgerError::new(R::Corruption));
                            }
                            Some(locator)
                        }
                        None if self.history_allocation_kind
                            == Some(HistoryAllocationKind::Configured) =>
                        {
                            return Err(LedgerError::new(R::Corruption));
                        }
                        None => {
                            let colocated_primary_task = tx
                                .query_row(
                                    "SELECT 1 FROM tasks WHERE id=?1",
                                    rusqlite::params![task.as_str()],
                                    |record| record.get::<_, i64>(0),
                                )
                                .optional()
                                .map_err(|error| history_error(&error))?
                                .is_some();
                            if colocated_primary_task {
                                return Err(LedgerError::new(R::Corruption));
                            }
                            None
                        }
                    }
                } else {
                    None
                };
                if retained_served_locator.as_ref().is_some_and(|locator| {
                    locator.identity.parent_attempt_id != row.identity.parent_attempt_id
                }) {
                    return commit_served_reservation_refusal(tx, row, R::Collision);
                }
                if let Some(parent) = row.identity.parent_attempt_id.as_ref() {
                    let prior: Option<(String, i64, String, Option<String>)> = tx
                        .query_row(
                            "SELECT execution_id, ordinal, status, task_id
                         FROM workflow_attempt_summaries WHERE attempt_id=?1",
                            rusqlite::params![parent.as_str()],
                            |record| {
                                Ok((
                                    record.get(0)?,
                                    record.get(1)?,
                                    record.get(2)?,
                                    record.get(3)?,
                                ))
                            },
                        )
                        .optional()
                        .map_err(|error| history_error(&error))?;
                    match prior {
                        Some((execution, ordinal, status, task_id)) => {
                            let expected_ordinal = ordinal.checked_add(1);
                            if execution != row.identity.execution_id.as_str()
                                || expected_ordinal != Some(i64::from(row.identity.ordinal))
                                || status != "terminal"
                                || task_id.as_deref()
                                    != row.task_id.as_ref().map(|task| task.as_str())
                            {
                                if served {
                                    return commit_served_reservation_refusal(
                                        tx,
                                        row,
                                        R::Collision,
                                    );
                                }
                                return Err(LedgerError::new(R::Collision));
                            }
                        }
                        None => {
                            let retained_parent: Option<(String, i64, Option<String>, i64)> = tx
                                .query_row(
                                    "SELECT execution_id, ordinal, task_id, history_disposition
                                     FROM attempt_identities WHERE attempt_id=?1",
                                    rusqlite::params![parent.as_str()],
                                    |record| {
                                        Ok((
                                            record.get(0)?,
                                            record.get(1)?,
                                            record.get(2)?,
                                            record.get(3)?,
                                        ))
                                    },
                                )
                                .optional()
                                .map_err(|error| history_error(&error))?;
                            let retained_parent_is_exact = served
                                || retained_parent.as_ref().is_some_and(
                                    |(execution, ordinal, task_id, disposition)| {
                                        execution == row.identity.execution_id.as_str()
                                            && ordinal.checked_add(1)
                                                == Some(i64::from(row.identity.ordinal))
                                            && task_id.as_deref()
                                                == row.task_id.as_ref().map(|task| task.as_str())
                                            && *disposition == 1
                                    },
                                );
                            if !retained_parent_is_exact {
                                if served {
                                    return commit_served_reservation_refusal(
                                        tx,
                                        row,
                                        R::Collision,
                                    );
                                }
                                return Err(LedgerError::new(R::Collision));
                            }
                        }
                    }
                } else {
                    let existing: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE execution_id=?1",
                            rusqlite::params![row.identity.execution_id.as_str()],
                            |record| record.get(0),
                        )
                        .map_err(|error| history_error(&error))?;
                    if existing != 0 {
                        if served {
                            return commit_served_reservation_refusal(tx, row, R::Collision);
                        }
                        return Err(LedgerError::new(R::Collision));
                    }
                }
                let cutoff = row
                    .started_ms
                    .saturating_sub(RETENTION_DAYS * 24 * 60 * 60 * 1000);
                let expired = {
                    let mut statement = tx
                        .prepare(
                            "SELECT attempt_id, charged_bytes FROM workflow_attempt_summaries
                         WHERE status='terminal' AND pinned=0 AND cleanup_pending=0
                           AND completed_ms < ?1
                         ORDER BY completed_ms, attempt_id LIMIT 1",
                        )
                        .map_err(|error| history_error(&error))?;
                    let rows = statement
                        .query_map(rusqlite::params![cutoff], |record| {
                            Ok((record.get::<_, String>(0)?, record.get::<_, i64>(1)?))
                        })
                        .map_err(|error| history_error(&error))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|error| history_error(&error))?
                };
                if configured_accounting_schema == Some(HistoryAccountingSchema::V2) {
                    if let Some((attempt_id, _)) = expired.first() {
                        let attempt_id = bridge_core::ids::AttemptId::parse(attempt_id.clone())
                            .map_err(|_| LedgerError::new(R::Corruption))?;
                        self.retain_one_configured_v2_attempt(
                            &tx,
                            &attempt_id,
                            wal_reset_proven,
                        )?;
                        #[cfg(test)]
                        history_mutation_failpoint(
                            self.history_path.as_deref(),
                            &attempt_id,
                            HistoryMutationFailpointKind::RetentionIo,
                        )?;
                        tx.commit().map_err(|error| history_error(&error))?;
                        return Ok(ReservationTransaction::Collected(attempt_id));
                    }
                }
                if let Some((attempt_id, charged_bytes)) = expired
                    .into_iter()
                    .next()
                    .filter(|_| {
                        configured_accounting_schema != Some(HistoryAccountingSchema::V2)
                    })
                {
                    let attempt_id = bridge_core::ids::AttemptId::parse(attempt_id)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    let charged_bytes = u64::try_from(charged_bytes)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    self.credit_configured_slot(&tx, true)?;
                    let changed = tx
                        .execute(
                            "DELETE FROM workflow_attempt_summaries
                         WHERE attempt_id=?1 AND status='terminal' AND pinned=0
                           AND cleanup_pending=0",
                            rusqlite::params![attempt_id.as_str()],
                        )
                        .map_err(|error| history_error(&error))?;
                    if changed != 1 {
                        return Err(LedgerError::new(R::Corruption));
                    }
                    let _ = charged_bytes;
                    #[cfg(test)]
                    history_mutation_failpoint(
                        self.history_path.as_deref(),
                        &attempt_id,
                        HistoryMutationFailpointKind::RetentionIo,
                    )?;
                    tx.commit().map_err(|error| history_error(&error))?;
                    return Ok(ReservationTransaction::Collected(attempt_id));
                }

                let configured_fits = if self.history_allocation_kind
                    == Some(HistoryAllocationKind::Configured)
                    && structured.is_some()
                {
                    !force_capacity_retention
                } else {
                    self.configured_allocation_has_capacity(&tx)?
                };
                let allocated_rows: i64 = tx
                    .query_row("SELECT COUNT(*) FROM workflow_attempt_summaries", [], |r| {
                        r.get(0)
                    })
                    .map_err(|e| history_error(&e))?;
                let charged: i64 = tx
                    .query_row(
                        "SELECT COALESCE(SUM(charged_bytes), 0) FROM workflow_attempt_summaries",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| history_error(&e))?;
                let identity_rows: i64 = tx
                    .query_row("SELECT COUNT(*) FROM attempt_identities", [], |record| {
                        record.get(0)
                    })
                    .map_err(|error| history_error(&error))?;
                let allocated_rows =
                    u64::try_from(allocated_rows).map_err(|_| LedgerError::new(R::Corruption))?;
                let charged =
                    u64::try_from(charged).map_err(|_| LedgerError::new(R::Corruption))?;
                let identity_rows =
                    u64::try_from(identity_rows).map_err(|_| LedgerError::new(R::Corruption))?;
                let incoming_identities = u64::from(!served);
                let authority_charge = identity_rows
                    .saturating_add(incoming_identities)
                    .saturating_mul(PERMANENT_IDENTITY_CHARGE);
                let logical_fits =
                    if self.history_allocation_kind == Some(HistoryAllocationKind::Configured) {
                        configured_fits
                    } else {
                        charged
                            .saturating_add(RESERVED_ROW_CHARGE)
                            .saturating_add(authority_charge)
                            <= MAX_CHARGED_BYTES
                    };
                let physical_charge = RESERVED_ROW_CHARGE
                    .saturating_add(incoming_identities.saturating_mul(PERMANENT_IDENTITY_CHARGE))
                    .saturating_add(structured_payload_precheck);
                let page_size: i64 = tx
                    .query_row("PRAGMA page_size", [], |record| record.get(0))
                    .map_err(|error| history_error(&error))?;
                let page_size =
                    u64::try_from(page_size).map_err(|_| LedgerError::new(R::Corruption))?;
                let rewrite_provision = u64::try_from(MAX_TERMINAL_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Schema))?
                    .saturating_add(page_size.saturating_mul(4));
                let physical_fits = self
                    .history_growth_fits(&tx, physical_charge.saturating_add(rewrite_provision))?;
                if !(allocated_rows < MAX_TERMINAL_ROWS && logical_fits && physical_fits) {
                    let victim: Option<(String, i64)> = tx
                        .query_row(
                            "SELECT attempt_id, charged_bytes FROM workflow_attempt_summaries
                         WHERE status='terminal' AND pinned=0 AND cleanup_pending=0
                         ORDER BY completed_ms, attempt_id LIMIT 1",
                            [],
                            |record| Ok((record.get(0)?, record.get(1)?)),
                        )
                        .optional()
                        .map_err(|e| history_error(&e))?;
                    let Some((victim, victim_charge)) = victim else {
                        if served {
                            return commit_served_reservation_refusal(
                                tx,
                                row,
                                R::CapacityProtected,
                            );
                        }
                        return Err(LedgerError::new(R::CapacityProtected));
                    };
                    let victim = bridge_core::ids::AttemptId::parse(victim)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    let victim_charge = u64::try_from(victim_charge)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    if configured_accounting_schema == Some(HistoryAccountingSchema::V2) {
                        self.retain_one_configured_v2_attempt(
                            &tx,
                            &victim,
                            wal_reset_proven,
                        )?;
                    } else {
                        self.credit_configured_slot(&tx, true)?;
                        let changed = tx
                            .execute(
                                "DELETE FROM workflow_attempt_summaries
                             WHERE attempt_id=?1 AND status='terminal' AND pinned=0
                               AND cleanup_pending=0",
                                rusqlite::params![victim.as_str()],
                            )
                            .map_err(|e| history_error(&e))?;
                        if changed != 1 {
                            return Err(LedgerError::new(R::Corruption));
                        }
                    }
                    let _ = victim_charge;
                    #[cfg(test)]
                    history_mutation_failpoint(
                        self.history_path.as_deref(),
                        &victim,
                        HistoryMutationFailpointKind::RetentionIo,
                    )?;
                    tx.commit().map_err(|error| history_error(&error))?;
                    return Ok(ReservationTransaction::Collected(victim));
                }

                let configured_v2_admission = if structured.is_some() {
                    self.begin_configured_v2_admission(&tx, wal_reset_proven)?
                } else {
                    None
                };
                if served {
                    let changed = tx
                        .execute(
                            "UPDATE attempt_identities SET history_disposition=1
                         WHERE attempt_id=?1 AND execution_id=?2 AND ordinal=?3
                           AND task_id=?4 AND owner_surface='served_task'
                           AND history_disposition=0",
                            rusqlite::params![
                                row.identity.attempt_id.as_str(),
                                row.identity.execution_id.as_str(),
                                i64::from(row.identity.ordinal),
                                row.task_id.as_ref().map(|task| task.as_str())
                            ],
                        )
                        .map_err(|error| history_error(&error))?;
                    if changed != 1 {
                        return Err(LedgerError::new(R::Collision));
                    }
                } else {
                    tx.execute(
                        "INSERT INTO attempt_identities(
                         attempt_id, execution_id, ordinal, task_id,
                         owner_surface, history_disposition)
                     VALUES(?1, ?2, ?3, ?4, ?5, 1)",
                        rusqlite::params![
                            row.identity.attempt_id.as_str(),
                            row.identity.execution_id.as_str(),
                            i64::from(row.identity.ordinal),
                            row.task_id.as_ref().map(|task| task.as_str()),
                            row.surface.as_str()
                        ],
                    )
                    .map_err(|error| {
                        if matches!(
                            error,
                            rusqlite::Error::SqliteFailure(
                                rusqlite::ffi::Error {
                                    code: rusqlite::ErrorCode::ConstraintViolation,
                                    ..
                                },
                                _
                            )
                        ) {
                            LedgerError::new(R::Collision)
                        } else {
                            history_error(&error)
                        }
                    })?;
                }
                let result = tx.execute(
                    "INSERT INTO workflow_attempt_summaries(
                attempt_id, execution_id, parent_attempt_id, ordinal, task_id,
                workflow, task_class, surface, policy, workload_fingerprint,
                workload_fingerprint_complete, started_ms, status, prompt_acceptance,
                pinned, charged_bytes, reservation_json, terminal_reserve,
                evidence_schema_version, structured_reservation_json, controls_json,
                controls_fingerprint, expected_node_count, policy_trigger_json)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'active',?13,?14,?15,?16,
                    zeroblob(?17),?18,?19,?20,?21,?22,NULL)",
                    rusqlite::params![
                        row.identity.attempt_id.as_str(),
                        row.identity.execution_id.as_str(),
                        row.identity.parent_attempt_id.as_ref().map(|v| v.as_str()),
                        i64::from(row.identity.ordinal),
                        row.task_id.as_ref().map(|v| v.as_str()),
                        row.workflow,
                        row.task_class,
                        row.surface.as_str(),
                        row.policy,
                        row.workload_fingerprint,
                        row.workload_fingerprint_complete,
                        row.started_ms,
                        row.prompt_acceptance,
                        row.pinned,
                        RETAINED_SUMMARY_CHARGE as i64,
                        reservation_json,
                        i64::try_from(MAX_TERMINAL_JSON_BYTES)
                            .map_err(|_| LedgerError::new(R::Schema))?,
                        structured.map_or(0_i64, |_| {
                            i64::from(
                                bridge_core::workflow_history::WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
                            )
                        }),
                        structured_reservation_json.as_deref(),
                        structured.map(|value| value.controls_json.as_str()),
                        structured.map(|value| value.controls_fingerprint.as_str()),
                        structured.map(|value| i64::from(value.expected_node_count)),
                    ],
                );
                match result {
                    Ok(_) => {
                        if let Some(structured) = structured {
                            let placeholder = node_placeholder
                                .as_deref()
                                .ok_or_else(|| LedgerError::new(R::Schema))?;
                            let mut insert = tx
                                .prepare(
                                    "INSERT INTO workflow_attempt_node_terminals(
                                         attempt_id, node_id, terminal_json, terminal_reserve)
                                     VALUES(?1, ?2, ?3, ?4)",
                                )
                                .map_err(|error| history_error(&error))?;
                            for node in &structured.nodes {
                                let changed = insert
                                    .execute(rusqlite::params![
                                        row.identity.attempt_id.as_str(),
                                        node.node.as_str(),
                                        placeholder,
                                        i64::try_from(
                                            bridge_core::execution_policy::MAX_NODE_TERMINAL_JSON_BYTES
                                        )
                                        .map_err(|_| LedgerError::new(R::Schema))?,
                                    ])
                                    .map_err(|error| history_error(&error))?;
                                if changed != 1 {
                                    return Err(LedgerError::new(R::Corruption));
                                }
                            }
                            drop(insert);
                            self.materialize_configured_v2_tickets(&tx, structured)?;
                        }
                        tx.execute(
                            "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                         VALUES(?1, ?2)",
                            rusqlite::params![
                                row.identity.attempt_id.as_str(),
                                i64::try_from(HISTORY_ATTACHMENT_CHARGE)
                                    .map_err(|_| LedgerError::new(R::Schema))?
                            ],
                        )
                        .map_err(|error| history_error(&error))?;
                        if !self.history_growth_fits(&tx, 0)? {
                            return Err(LedgerError::new(R::CapacityProtected));
                        }
                        #[cfg(test)]
                        history_mutation_failpoint(
                            self.history_path.as_deref(),
                            &row.identity.attempt_id,
                            HistoryMutationFailpointKind::AdmissionCapacity,
                        )?;
                        if let Some(structured) = structured {
                            self.finish_configured_v2_admission(
                                &tx,
                                structured,
                                configured_v2_admission,
                            )?;
                        } else {
                            self.debit_configured_slot(&tx)?;
                        }
                        self.ensure_terminal_rewrite_headroom(&tx)?;
                        #[cfg(test)]
                        history_mutation_failpoint(
                            self.history_path.as_deref(),
                            &row.identity.attempt_id,
                            HistoryMutationFailpointKind::AdmissionIo,
                        )?;
                        tx.commit().map_err(|e| history_error(&e))?;
                        Ok(ReservationTransaction::Admitted)
                    }
                    Err(rusqlite::Error::SqliteFailure(err, _))
                        if err.code == rusqlite::ErrorCode::ConstraintViolation =>
                    {
                        Err(LedgerError::new(R::Collision))
                    }
                    Err(error) => Err(history_error(&error)),
                }
            });
            match transaction_result {
                Ok(ReservationTransaction::Collected(victim)) => {
                    force_capacity_retention = false;
                    if let Err(error) = self.remove_history_attempt_lock_file(&victim) {
                        break Err(error);
                    }
                    if let Err(error) = self.checkpoint_and_verify_history_size() {
                        break Err(error);
                    }
                }
                Err(error)
                    if structured.is_some()
                        && self.history_allocation_kind
                            == Some(HistoryAllocationKind::Configured)
                        && error.reason == R::CapacityProtected
                        && !force_capacity_retention =>
                {
                    // Exact V2 charge is knowable only after materialization. Roll that
                    // transaction back, then force the existing one-victim maintenance path
                    // before retrying admission. Each loop either commits one deletion or
                    // refuses, so an intrinsically oversized attempt cannot spin in place.
                    force_capacity_retention = true;
                }
                outcome => break outcome,
            }
        };
        match result {
            Ok(ReservationTransaction::Admitted) => {
                self.checkpoint_after_committed_history_mutation("reserve");
                Ok(())
            }
            Ok(ReservationTransaction::Collected(_)) => {
                unreachable!("a committed retention victim always restarts admission")
            }
            Err(error) => {
                if lease_acquired {
                    if let Err(cleanup_error) =
                        self.release_history_attempt_lease(&row.identity.attempt_id)
                    {
                        tracing::warn!(
                            attempt = row.identity.attempt_id.as_str(),
                            reason = cleanup_error.reason.as_str(),
                            "failed reservation lease cleanup deferred"
                        );
                    }
                }
                Err(error)
            }
        }
    }
}

#[async_trait::async_trait]
impl bridge_core::workflow_history::WorkflowHistoryStore for SqliteStore {
    async fn reserve(
        &self,
        row: &bridge_core::workflow_history::AttemptReservation,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        self.reserve_history_internal(row, None).await
    }

    async fn reserve_v2(
        &self,
        row: &bridge_core::workflow_history::AttemptReservationV2,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        row.validate()?;
        self.reserve_history_internal(&row.reservation, Some(row))
            .await
    }

    async fn reserve_v3(
        &self,
        row: &bridge_core::workflow_history::AttemptReservationV3,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, HISTORY_ATTACHMENT_CHARGE,
            MAX_TERMINAL_JSON_BYTES, RETAINED_SUMMARY_CHARGE, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
        };
        row.validate()?;
        let reservation_json =
            serde_json::to_string(&row.reservation).map_err(|_| LedgerError::new(R::Schema))?;
        let structured_json =
            serde_json::to_string(row).map_err(|_| LedgerError::new(R::Schema))?;
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        let cleanup_rows = row
            .nodes
            .iter()
            .map(|node| {
                let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::pending(
                    node.resource_flight_id.clone(),
                );
                String::from_utf8(
                    cleanup
                        .encode_canonical()
                        .map_err(|_| LedgerError::new(R::Schema))?,
                )
                .map_err(|_| LedgerError::new(R::Schema))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let v2_finish_row = bridge_core::workflow_history::AttemptReservationV2 {
            schema_version: bridge_core::workflow_history::WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
            reservation: row.reservation.clone(),
            controls_json: row.controls_json.clone(),
            controls_fingerprint: row.controls_fingerprint.clone(),
            expected_node_count: row.expected_node_count,
            nodes: row
                .nodes
                .iter()
                .map(
                    |node| bridge_core::workflow_history::HistoryNodeReservationV1 {
                        node: node.node.clone(),
                        sorted_ordinal: node.sorted_ordinal,
                    },
                )
                .collect(),
        };

        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let lease_acquired =
            self.acquire_history_attempt_lease(&row.reservation.identity.attempt_id)?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_admission =
                self.begin_configured_v2_admission(&tx, wal_reset_proven)?;
            if row.reservation.surface
                == bridge_core::workflow_history::ExecutionSurface::ServedTask
            {
                let changed = tx
                    .execute(
                        "UPDATE attempt_identities SET history_disposition=1
                         WHERE attempt_id=?1 AND execution_id=?2 AND ordinal=?3
                           AND task_id=?4 AND owner_surface='served_task'
                           AND history_disposition=0",
                        rusqlite::params![
                            row.reservation.identity.attempt_id.as_str(),
                            row.reservation.identity.execution_id.as_str(),
                            i64::from(row.reservation.identity.ordinal),
                            row.reservation.task_id.as_ref().map(|task| task.as_str())
                        ],
                    )
                    .map_err(|error| history_error(&error))?;
                if changed != 1 {
                    return Err(LedgerError::new(R::Collision));
                }
            } else {
                tx.execute(
                    "INSERT INTO attempt_identities(
                         attempt_id, execution_id, ordinal, task_id,
                         owner_surface, history_disposition)
                     VALUES(?1, ?2, ?3, ?4, ?5, 1)",
                    rusqlite::params![
                        row.reservation.identity.attempt_id.as_str(),
                        row.reservation.identity.execution_id.as_str(),
                        i64::from(row.reservation.identity.ordinal),
                        row.reservation.task_id.as_ref().map(|task| task.as_str()),
                        row.reservation.surface.as_str()
                    ],
                )
                .map_err(|error| {
                    if matches!(
                        error,
                        rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error {
                                code: rusqlite::ErrorCode::ConstraintViolation,
                                ..
                            },
                            _
                        )
                    ) {
                        LedgerError::new(R::Collision)
                    } else {
                        history_error(&error)
                    }
                })?;
            }
            tx.execute(
                "INSERT INTO workflow_attempt_summaries(
                    attempt_id, execution_id, parent_attempt_id, ordinal, task_id,
                    workflow, task_class, surface, policy, workload_fingerprint,
                    workload_fingerprint_complete, started_ms, status, prompt_acceptance,
                    pinned, charged_bytes, reservation_json, terminal_reserve,
                    evidence_schema_version, structured_reservation_json, controls_json,
                    controls_fingerprint, expected_node_count, policy_trigger_json)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'active',?13,?14,?15,?16,
                        zeroblob(?17),?18,?19,?20,?21,?22,NULL)",
                rusqlite::params![
                    row.reservation.identity.attempt_id.as_str(),
                    row.reservation.identity.execution_id.as_str(),
                    row.reservation
                        .identity
                        .parent_attempt_id
                        .as_ref()
                        .map(|v| v.as_str()),
                    i64::from(row.reservation.identity.ordinal),
                    row.reservation.task_id.as_ref().map(|v| v.as_str()),
                    row.reservation.workflow,
                    row.reservation.task_class,
                    row.reservation.surface.as_str(),
                    row.reservation.policy,
                    row.reservation.workload_fingerprint,
                    row.reservation.workload_fingerprint_complete,
                    row.reservation.started_ms,
                    row.reservation.prompt_acceptance,
                    row.reservation.pinned,
                    RETAINED_SUMMARY_CHARGE as i64,
                    reservation_json,
                    i64::try_from(MAX_TERMINAL_JSON_BYTES)
                        .map_err(|_| LedgerError::new(R::Schema))?,
                    i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3),
                    structured_json,
                    row.controls_json,
                    row.controls_fingerprint,
                    i64::from(row.expected_node_count),
                ],
            )
            .map_err(|error| {
                if matches!(
                    error,
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error {
                            code: rusqlite::ErrorCode::ConstraintViolation,
                            ..
                        },
                        _
                    )
                ) {
                    LedgerError::new(R::Collision)
                } else {
                    history_error(&error)
                }
            })?;
            let mut insert_primary = tx
                .prepare(
                    "INSERT INTO workflow_attempt_node_primaries_v3(
                         attempt_id, node_id, primary_json, primary_reserve)
                     VALUES(?1, ?2, ?3, ?4)",
                )
                .map_err(|error| history_error(&error))?;
            let mut insert_cleanup = tx
                .prepare(
                    "INSERT INTO workflow_attempt_node_cleanups_v2(
                         attempt_id, node_id, cleanup_json, cleanup_reserve)
                     VALUES(?1, ?2, ?3, ?4)",
                )
                .map_err(|error| history_error(&error))?;
            for (node, cleanup_json) in row.nodes.iter().zip(&cleanup_rows) {
                let primary_changed = insert_primary
                    .execute(rusqlite::params![
                        row.reservation.identity.attempt_id.as_str(),
                        node.node.as_str(),
                        placeholder.as_str(),
                        i64::try_from(
                            bridge_core::execution_policy::MAX_NODE_PRIMARY_RECORD_JSON_BYTES,
                        )
                        .map_err(|_| LedgerError::new(R::Schema))?,
                    ])
                    .map_err(|error| history_error(&error))?;
                let cleanup_changed = insert_cleanup
                    .execute(rusqlite::params![
                        row.reservation.identity.attempt_id.as_str(),
                        node.node.as_str(),
                        cleanup_json,
                        i64::try_from(
                            bridge_core::execution_policy::MAX_NODE_CLEANUP_RECORD_JSON_BYTES,
                        )
                        .map_err(|_| LedgerError::new(R::Schema))?,
                    ])
                    .map_err(|error| history_error(&error))?;
                if primary_changed != 1 || cleanup_changed != 1 {
                    return Err(LedgerError::new(R::Corruption));
                }
            }
            drop(insert_primary);
            drop(insert_cleanup);
            self.materialize_configured_v3_tickets(&tx, row)?;
            tx.execute(
                "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                 VALUES(?1, ?2)",
                rusqlite::params![
                    row.reservation.identity.attempt_id.as_str(),
                    i64::try_from(HISTORY_ATTACHMENT_CHARGE)
                        .map_err(|_| LedgerError::new(R::Schema))?
                ],
            )
            .map_err(|error| history_error(&error))?;
            if !self.history_growth_fits(&tx, 0)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            self.finish_configured_v2_admission(&tx, &v2_finish_row, configured_v2_admission)?;
            self.ensure_terminal_rewrite_headroom(&tx)?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(())
        });
        match result {
            Ok(()) => {
                self.checkpoint_after_committed_history_mutation("reserve_v3");
                Ok(())
            }
            Err(error) => {
                if lease_acquired {
                    if let Err(cleanup_error) =
                        self.release_history_attempt_lease(&row.reservation.identity.attempt_id)
                    {
                        tracing::warn!(
                            attempt = row.reservation.identity.attempt_id.as_str(),
                            reason = cleanup_error.reason.as_str(),
                            "failed V3 reservation lease cleanup deferred"
                        );
                    }
                }
                Err(error)
            }
        }
    }

    async fn commit_node_terminal_v2(
        &self,
        id: &bridge_core::ids::AttemptId,
        node: &bridge_core::ids::NodeId,
        terminal_json: &str,
        policy_trigger_json: Option<&str>,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::execution_policy::{
            ControlEventIdV1, FanOutPolicyNameV1, FanOutPolicyV1, FrozenWorkflowControlsV1,
            NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
        };
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };

        let terminal = NodeTerminalV1::decode_canonical(terminal_json.as_bytes())
            .map_err(|_| LedgerError::new(R::Schema))?;
        let trigger = policy_trigger_json
            .map(|encoded| {
                PolicyTriggerV1::decode_canonical(encoded.as_bytes())
                    .map_err(|_| LedgerError::new(R::Schema))
            })
            .transpose()?;
        if terminal.policy_trigger_id.as_ref() != trigger.as_ref().map(|value| &value.id) {
            return Err(LedgerError::new(R::Schema));
        }

        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let evidence = load_structured_history_evidence(&tx, id)?
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let admitted = evidence
                .reservation
                .node(node)
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let controls: FrozenWorkflowControlsV1 =
                serde_json::from_str(&evidence.reservation.controls_json)
                    .map_err(|_| LedgerError::new(R::Corruption))?;
            if let Some(trigger) = trigger.as_ref() {
                let expected_grace = match controls.fan_out {
                    FanOutPolicyV1::FixedGrace { grace_ms } => Some(grace_ms),
                    FanOutPolicyV1::BoundedIndependent | FanOutPolicyV1::FailFast => None,
                };
                if matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent)
                    || !matches!(
                        terminal.primary,
                        NodePrimaryDispositionV1::Failed | NodePrimaryDispositionV1::TimedOut
                    )
                    || trigger.id != ControlEventIdV1::for_attempt(id, 0)
                    || trigger.node
                        != PolicyNodeRefV1::from_node_id(admitted.sorted_ordinal, node.as_str())
                    || trigger.policy != FanOutPolicyNameV1::from(&controls.fan_out)
                    || trigger.grace_ms != expected_grace
                {
                    return Err(LedgerError::new(R::Schema));
                }
            }
            let mut ticket_keys = vec![ConfiguredV2TicketKey::attempt(
                id,
                crate::history_accounting::MutationKindV2::NodeTerminal,
                admitted.sorted_ordinal,
            )];
            if trigger.is_some() {
                ticket_keys.push(ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::TriggerBarrier,
                    0,
                ));
            }
            let configured_v2_mutation =
                self.begin_configured_v2_mutation(&tx, ticket_keys, wal_reset_proven)?;
            if evidence
                .policy_trigger_json
                .as_deref()
                .is_some_and(|persisted| {
                    policy_trigger_json.is_some_and(|value| value != persisted)
                })
            {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Conflict);
            }

            let persisted: Option<(String, i64)> = tx
                .query_row(
                    "SELECT terminal_json, terminal_reserve
                 FROM workflow_attempt_node_terminals
                 WHERE attempt_id=?1 AND node_id=?2",
                    rusqlite::params![id.as_str(), node.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((persisted_terminal, terminal_reserve)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if terminal_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_TERMINAL_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let placeholder = bridge_core::workflow_history::node_terminal_placeholder_v1();
            if persisted_terminal != placeholder {
                let write = if persisted_terminal == terminal_json
                    && policy_trigger_json
                        .is_none_or(|value| evidence.policy_trigger_json.as_deref() == Some(value))
                {
                    TerminalWrite::Replayed
                } else {
                    TerminalWrite::Conflict
                };
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(write);
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            if !self.history_growth_fits(&tx, 0)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            if let Some(trigger_json) = policy_trigger_json {
                let changed = tx
                    .execute(
                        "UPDATE workflow_attempt_summaries
                     SET policy_trigger_json=?2
                     WHERE attempt_id=?1 AND status='active'
                       AND evidence_schema_version=1
                       AND (policy_trigger_json IS NULL OR policy_trigger_json=?2)",
                        rusqlite::params![id.as_str(), trigger_json],
                    )
                    .map_err(|error| history_error(&error))?;
                if changed != 1 {
                    return Ok(TerminalWrite::Conflict);
                }
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_node_terminals
                 SET terminal_json=?3
                 WHERE attempt_id=?1 AND node_id=?2 AND terminal_json=?4
                   AND terminal_reserve=2048",
                    rusqlite::params![id.as_str(), node.as_str(), terminal_json, placeholder],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Ok(TerminalWrite::Conflict);
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(TerminalWrite::Applied)
        })?;
        self.checkpoint_after_committed_history_mutation("commit_node_terminal_v2");
        Ok(result)
    }

    async fn structured_evidence_v2(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<
        Option<bridge_core::workflow_history::AttemptStructuredEvidenceV1>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        load_structured_history_evidence(&conn, id)
    }

    async fn commit_node_primary_v3(
        &self,
        id: &bridge_core::ids::AttemptId,
        node: &bridge_core::ids::NodeId,
        primary_json: &str,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };
        bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
            primary_json.as_bytes(),
        )
        .map_err(|_| LedgerError::new(R::Schema))?;
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let evidence = load_structured_history_evidence_v3(&tx, id)?
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let admitted = evidence
                .reservation
                .node(node)
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::NodeTerminal,
                    admitted.sorted_ordinal,
                )],
                wal_reset_proven,
            )?;
            let persisted: Option<(String, i64)> = tx
                .query_row(
                    "SELECT primary_json, primary_reserve
                     FROM workflow_attempt_node_primaries_v3
                     WHERE attempt_id=?1 AND node_id=?2",
                    rusqlite::params![id.as_str(), node.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((persisted_primary, primary_reserve)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if primary_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_PRIMARY_RECORD_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
            if persisted_primary != placeholder {
                let write = if persisted_primary == primary_json {
                    TerminalWrite::Replayed
                } else {
                    TerminalWrite::Conflict
                };
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(write);
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_node_primaries_v3
                     SET primary_json=?3
                     WHERE attempt_id=?1 AND node_id=?2 AND primary_json=?4
                       AND primary_reserve=1536",
                    rusqlite::params![id.as_str(), node.as_str(), primary_json, placeholder],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Ok(TerminalWrite::Conflict);
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(TerminalWrite::Applied)
        })?;
        self.checkpoint_after_committed_history_mutation("commit_node_primary_v3");
        Ok(result)
    }

    async fn settle_node_cleanup_v3(
        &self,
        id: &bridge_core::ids::AttemptId,
        node: &bridge_core::ids::NodeId,
        cleanup_json: &str,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };
        let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
            cleanup_json.as_bytes(),
        )
        .map_err(|_| LedgerError::new(R::Schema))?;
        if cleanup.cleanup.is_pending() {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let evidence = load_structured_history_evidence_v3(&tx, id)?
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let admitted = evidence
                .reservation
                .node(node)
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            cleanup
                .validate_for_attempt(id, &admitted.resource_flight_id)
                .map_err(|_| LedgerError::new(R::Schema))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::CleanupSettlement,
                    admitted.sorted_ordinal,
                )],
                wal_reset_proven,
            )?;
            let persisted: Option<(String, i64)> = tx
                .query_row(
                    "SELECT cleanup_json, cleanup_reserve
                     FROM workflow_attempt_node_cleanups_v2
                     WHERE attempt_id=?1 AND node_id=?2",
                    rusqlite::params![id.as_str(), node.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((persisted_cleanup_json, cleanup_reserve)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if cleanup_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_CLEANUP_RECORD_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
            {
                return Err(LedgerError::new(R::Corruption));
            }
            if persisted_cleanup_json == cleanup_json {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Replayed);
            }
            let persisted_cleanup =
                bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
                    persisted_cleanup_json.as_bytes(),
                )
                .map_err(|_| LedgerError::new(R::Corruption))?;
            if !persisted_cleanup.cleanup.is_pending() {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Conflict);
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_node_cleanups_v2
                     SET cleanup_json=?3
                     WHERE attempt_id=?1 AND node_id=?2 AND cleanup_json=?4
                       AND cleanup_reserve=2048",
                    rusqlite::params![
                        id.as_str(),
                        node.as_str(),
                        cleanup_json,
                        persisted_cleanup_json
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Ok(TerminalWrite::Conflict);
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(TerminalWrite::Applied)
        })?;
        self.checkpoint_after_committed_history_mutation("settle_node_cleanup_v3");
        Ok(result)
    }

    async fn structured_evidence_v3(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<
        Option<bridge_core::workflow_history::AttemptStructuredEvidenceV3>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        load_structured_history_evidence_v3(&conn, id)
    }

    async fn mark_prompt_acceptance(
        &self,
        id: &bridge_core::ids::AttemptId,
        acceptance: &str,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        if acceptance != "not_dispatched" && acceptance != "dispatch_uncertain" {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::PromptAcceptance,
                    0,
                )],
                wal_reset_proven,
            )?;
            let persisted: Option<String> = tx
                .query_row(
                    "SELECT prompt_acceptance FROM workflow_attempt_summaries
                 WHERE attempt_id=?1 AND status='active'",
                    rusqlite::params![id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let persisted = persisted.ok_or_else(|| LedgerError::new(R::Schema))?;
            if persisted == acceptance {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(());
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let growth = u64::try_from(acceptance.len()).unwrap_or(u64::MAX);
            if !self.history_growth_fits(&tx, growth)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_summaries
                 SET prompt_acceptance=?2
                 WHERE attempt_id=?1 AND status='active'
                   AND prompt_acceptance IN ('not_dispatched','unknown','dispatch_uncertain')
                   AND (prompt_acceptance=?2 OR ?2='dispatch_uncertain')",
                    rusqlite::params![id.as_str(), acceptance],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Schema));
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(())
        })?;
        self.checkpoint_after_committed_history_mutation("mark_prompt_acceptance");
        Ok(())
    }

    async fn terminalize(
        &self,
        id: &bridge_core::ids::AttemptId,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            AttemptTerminal, LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };
        terminal.validate()?;
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::AttemptTerminal,
                    0,
                )],
                wal_reset_proven,
            )?;
            if let Some(evidence) = load_structured_history_evidence(&tx, id)? {
                validate_structured_history_coherence(id, &evidence, true)?;
                if structured_history_node_counts(&evidence)? != terminal.node_counts
                    || evidence.policy_trigger_json != terminal.policy_trigger_json
                {
                    return Err(LedgerError::new(R::Schema));
                }
            }
            let existing: Option<(String, Option<String>, String, Option<i64>, i64)> = tx
                .query_row(
                    "SELECT status, terminal_json, prompt_acceptance,
                            length(terminal_reserve), cleanup_pending
                     FROM workflow_attempt_summaries WHERE attempt_id=?1",
                    rusqlite::params![id.as_str()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((
                status,
                prior,
                persisted_prompt_acceptance,
                terminal_reserve,
                cleanup_pending,
            )) = existing
            else {
                return Err(LedgerError::new(R::Schema));
            };
            let mut canonical = terminal.clone();
            canonical.prompt_acceptance =
                bridge_core::workflow_history::conservative_prompt_acceptance(
                    &persisted_prompt_acceptance,
                    &terminal.prompt_acceptance,
                )?;
            canonical.validate()?;
            let json =
                serde_json::to_string(&canonical).map_err(|_| LedgerError::new(R::Schema))?;
            let canonical_cleanup_pending = canonical.cleanup_disposition == "pending";
            if status == "terminal" {
                let persisted_terminal = prior
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<AttemptTerminal>(value).ok())
                    .ok_or_else(|| LedgerError::new(R::Corruption))?;
                persisted_terminal
                    .validate()
                    .map_err(|_| LedgerError::new(R::Corruption))?;
                if history_persisted_bool(cleanup_pending)?
                    != (persisted_terminal.cleanup_disposition == "pending")
                {
                    return Err(LedgerError::new(R::Corruption));
                }
                let write = if prior.as_deref() == Some(json.as_str()) {
                    TerminalWrite::Replayed
                } else {
                    TerminalWrite::Conflict
                };
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(write);
            }
            if history_persisted_bool(cleanup_pending)? {
                return Err(LedgerError::new(R::Corruption));
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let terminal_reserve = terminal_reserve
                .map(u64::try_from)
                .transpose()
                .map_err(|_| LedgerError::new(R::Corruption))?
                .unwrap_or(0);
            let terminal_growth = u64::try_from(json.len())
                .unwrap_or(u64::MAX)
                .saturating_sub(terminal_reserve);
            self.ensure_terminal_rewrite_headroom(&tx)?;
            if !self.history_growth_fits(&tx, terminal_growth)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_summaries SET status='terminal', completed_ms=?2,
                outcome=?3, degraded=?4, producer_terminal=?5, final_message=?6,
                process_liveness=?7, terminal_evidence_capability=?8,
                terminal_evidence_version=?9, terminal_evidence_source=?10,
                terminal_evidence_complete=?11, telemetry_complete=?12,
                prompt_acceptance=?13, terminal_json=?14, cleanup_pending=?15,
                terminal_reserve=NULL
             WHERE attempt_id=?1 AND status='active'",
                    rusqlite::params![
                        id.as_str(),
                        canonical.completed_ms,
                        canonical.outcome,
                        canonical.degraded,
                        canonical.producer_terminal,
                        canonical.final_message,
                        canonical.process_liveness,
                        canonical.terminal_evidence_capability,
                        canonical.terminal_evidence_version,
                        canonical.terminal_evidence_source,
                        canonical.terminal_evidence_complete,
                        canonical.telemetry_complete,
                        canonical.prompt_acceptance,
                        json,
                        canonical_cleanup_pending
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed == 1 {
                if configured_v2_mutation.is_some() {
                    let mut retire = vec![
                        ConfiguredV2TicketKey::attempt(
                            id,
                            crate::history_accounting::MutationKindV2::BootReconciliation,
                            0,
                        ),
                        ConfiguredV2TicketKey::attempt(
                            id,
                            crate::history_accounting::MutationKindV2::PromptAcceptance,
                            0,
                        ),
                    ];
                    if !canonical_cleanup_pending {
                        retire.push(ConfiguredV2TicketKey::attempt(
                            id,
                            crate::history_accounting::MutationKindV2::CleanupSettlement,
                            0,
                        ));
                    }
                    let trigger_ticket: Option<i64> = tx
                        .query_row(
                            "SELECT state FROM workflow_history_mutation_reserve
                             WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=0",
                            rusqlite::params![
                                id.as_str(),
                                crate::history_accounting::MutationKindV2::TriggerBarrier.code(),
                            ],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|error| history_error(&error))?;
                    if trigger_ticket.is_some() {
                        retire.push(ConfiguredV2TicketKey::attempt(
                            id,
                            crate::history_accounting::MutationKindV2::TriggerBarrier,
                            0,
                        ));
                    }
                    self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &retire)?;
                } else {
                    self.increment_configured_terminal_rows(&tx)?;
                }
                self.ensure_terminal_rewrite_headroom(&tx)?;
                #[cfg(test)]
                history_mutation_failpoint(
                    self.history_path.as_deref(),
                    id,
                    HistoryMutationFailpointKind::TerminalSqliteFull,
                )?;
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Applied);
            }
            Err(LedgerError::new(R::Io))
        });
        match result {
            Ok(write) => {
                self.checkpoint_after_committed_history_mutation("terminalize");
                if let Err(error) = self.release_history_attempt_lease(id) {
                    tracing::warn!(
                        attempt = id.as_str(),
                        reason = error.reason.as_str(),
                        "terminalization committed; stale lease-file cleanup deferred"
                    );
                }
                Ok(write)
            }
            Err(error) => Err(error),
        }
    }

    async fn settle_cleanup(
        &self,
        id: &bridge_core::ids::AttemptId,
        disposition: &str,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            AttemptTerminal, LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };
        if !matches!(
            disposition,
            "complete" | "retained" | "preserved" | "unknown" | "failed"
        ) {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::CleanupSettlement,
                    0,
                )],
                wal_reset_proven,
            )?;
            let prior: Option<(String, i64)> = tx
                .query_row(
                    "SELECT terminal_json, cleanup_pending FROM workflow_attempt_summaries
                 WHERE attempt_id=?1 AND status='terminal'",
                    rusqlite::params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((prior, cleanup_pending)) = prior else {
                return Err(LedgerError::new(R::Schema));
            };
            let cleanup_pending = history_persisted_bool(cleanup_pending)?;
            let mut terminal: AttemptTerminal =
                serde_json::from_str(&prior).map_err(|_| LedgerError::new(R::Corruption))?;
            terminal
                .validate()
                .map_err(|_| LedgerError::new(R::Corruption))?;
            if terminal.cleanup_disposition == disposition {
                if cleanup_pending {
                    return Err(LedgerError::new(R::Corruption));
                }
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Replayed);
            }
            if terminal.cleanup_disposition != "pending" {
                if cleanup_pending {
                    return Err(LedgerError::new(R::Corruption));
                }
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Conflict);
            }
            if !cleanup_pending {
                return Err(LedgerError::new(R::Corruption));
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            terminal.cleanup_disposition = disposition.to_owned();
            terminal.validate()?;
            let updated =
                serde_json::to_string(&terminal).map_err(|_| LedgerError::new(R::Schema))?;
            let growth =
                u64::try_from(updated.len().saturating_sub(prior.len())).unwrap_or(u64::MAX);
            if !self.history_growth_fits(&tx, growth)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_summaries
                 SET terminal_json=?2, cleanup_pending=0
                 WHERE attempt_id=?1 AND status='terminal' AND terminal_json=?3
                   AND cleanup_pending=1",
                    rusqlite::params![id.as_str(), updated, prior],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Ok(TerminalWrite::Conflict);
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(TerminalWrite::Applied)
        })?;
        if result == TerminalWrite::Applied {
            self.checkpoint_after_committed_history_mutation("settle_cleanup");
        }
        Ok(result)
    }

    async fn record_activity_tally(
        &self,
        id: &bridge_core::ids::AttemptId,
        tally: &bridge_core::attempt_activity::ActivityTally,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let json = serde_json::to_string(tally).map_err(|_| LedgerError::new(R::Schema))?;
        if json.len() > bridge_core::attempt_activity::MAX_ATTACHMENT_ENCODING_BYTES {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::FinalActivity,
                    0,
                )],
                wal_reset_proven,
            )?;
            let prior: Option<(Option<String>, i64)> = tx
                .query_row(
                    "SELECT activity_json, activity_overflow
                     FROM workflow_history_attachment WHERE attempt_id=?1",
                    rusqlite::params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((prior_json, prior_overflow)) = prior else {
                return Err(LedgerError::new(R::Schema));
            };
            let prior_overflow = history_persisted_bool(prior_overflow)?;
            if prior_json.as_deref() == Some(json.as_str()) && prior_overflow == tally.overflowed {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(());
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved() || prior_json.is_some())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let changed = if configured_v2_mutation.is_some() {
                tx.execute(
                    "UPDATE workflow_history_attachment
                     SET activity_json=?2, activity_overflow=?3
                     WHERE attempt_id=?1 AND activity_json IS NULL",
                    rusqlite::params![id.as_str(), json, tally.overflowed],
                )
            } else {
                tx.execute(
                    "UPDATE workflow_history_attachment
                     SET activity_json=?2, activity_overflow=?3 WHERE attempt_id=?1",
                    rusqlite::params![id.as_str(), json, tally.overflowed],
                )
            }
            .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Schema));
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(())
        })?;
        self.checkpoint_after_committed_history_mutation("record_activity_tally");
        Ok(())
    }

    async fn activity_tally(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<
        Option<bridge_core::attempt_activity::ActivityTally>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let json: Option<Option<String>> = conn
            .query_row(
                "SELECT activity_json FROM workflow_history_attachment WHERE attempt_id=?1",
                rusqlite::params![id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| history_error(&error))?;
        json.flatten()
            .map(|value| serde_json::from_str(&value).map_err(|_| LedgerError::new(R::Corruption)))
            .transpose()
    }

    async fn set_pinned(
        &self,
        id: &bridge_core::ids::AttemptId,
        pinned: bool,
    ) -> Result<bool, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            AttemptReservation, LedgerError, LedgerUnavailableReason as R,
        };

        let _admission_lease = self.acquire_history_admission_lease()?;
        #[cfg(test)]
        history_transaction_pause(
            self.history_path.as_deref(),
            HistoryTransactionPausePoint::SetPinned,
        );
        self.checkpoint_and_verify_history_size()?;
        let changed = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let persisted: Option<(i64, String, Option<String>)> = tx
                .query_row(
                    "SELECT pinned, reservation_json, structured_reservation_json
                 FROM workflow_attempt_summaries WHERE attempt_id=?1",
                    rusqlite::params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((persisted_pinned, reservation_json, structured_reservation_json)) = persisted
            else {
                return Err(LedgerError::new(R::Schema));
            };
            let mut reservation: AttemptReservation = serde_json::from_str(&reservation_json)
                .map_err(|_| LedgerError::new(R::Corruption))?;
            if reservation.identity.attempt_id != *id
                || !matches!(persisted_pinned, 0 | 1)
                || (persisted_pinned == 1) != reservation.pinned
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let changed = reservation.pinned != pinned;
            if changed {
                let configured_v2_mutation = self.begin_configured_v2_dynamic_mutation(
                    &tx,
                    crate::history_accounting::MutationKindV2::PinChange,
                    wal_reset_proven,
                )?;
                reservation.pinned = pinned;
                reservation.validate()?;
                let updated_reservation_json =
                    serde_json::to_string(&reservation).map_err(|_| LedgerError::new(R::Schema))?;
                let updated_structured_json = structured_reservation_json
                    .as_deref()
                    .map(|encoded| {
                        let mut structured: bridge_core::workflow_history::AttemptReservationV2 =
                            serde_json::from_str(encoded)
                                .map_err(|_| LedgerError::new(R::Corruption))?;
                        if structured.reservation.identity.attempt_id != *id {
                            return Err(LedgerError::new(R::Corruption));
                        }
                        structured.reservation.pinned = pinned;
                        structured.validate()?;
                        serde_json::to_string(&structured).map_err(|_| LedgerError::new(R::Schema))
                    })
                    .transpose()?;
                let growth = u64::try_from(
                    updated_reservation_json
                        .len()
                        .saturating_sub(reservation_json.len())
                        .saturating_add(
                            updated_structured_json
                                .as_ref()
                                .zip(structured_reservation_json.as_ref())
                                .map_or(0, |(updated, prior)| {
                                    updated.len().saturating_sub(prior.len())
                                }),
                        ),
                )
                .unwrap_or(u64::MAX);
                if !self.history_growth_fits(&tx, growth)? {
                    return Err(LedgerError::new(R::CapacityProtected));
                }
                let updated = tx
                    .execute(
                        "UPDATE workflow_attempt_summaries
                     SET pinned=?2, reservation_json=?3, structured_reservation_json=?4
                     WHERE attempt_id=?1",
                        rusqlite::params![
                            id.as_str(),
                            pinned,
                            updated_reservation_json,
                            updated_structured_json.as_deref()
                        ],
                    )
                    .map_err(|error| history_error(&error))?;
                if updated != 1 {
                    return Err(LedgerError::new(R::Io));
                }
                self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            }
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(changed)
        })?;
        self.checkpoint_after_committed_history_mutation("set_pinned");
        Ok(changed)
    }

    async fn interrupt_active(
        &self,
        completed_ms: i64,
    ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
        self.interrupt_active_sync(completed_ms, &[])
    }

    async fn interrupt_active_excluding(
        &self,
        completed_ms: i64,
        excluded: &[bridge_core::ids::AttemptId],
    ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
        self.interrupt_active_sync(completed_ms, excluded)
    }

    async fn latest_reservation_for_task(
        &self,
        task: &bridge_core::ids::TaskId,
    ) -> Result<
        Option<bridge_core::workflow_history::AttemptReservation>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        struct PersistedLatestReservation {
            attempt_id: String,
            execution_id: String,
            parent_attempt_id: Option<String>,
            ordinal: i64,
            task_id: Option<String>,
            workflow: String,
            task_class: String,
            surface: String,
            policy: String,
            workload_fingerprint: String,
            workload_fingerprint_complete: i64,
            started_ms: i64,
            pinned: i64,
            reservation_json: String,
            authority_attempt_id: Option<String>,
            authority_execution_id: Option<String>,
            authority_ordinal: Option<i64>,
            authority_task_id: Option<String>,
            authority_surface: Option<String>,
            authority_history_disposition: Option<i64>,
        }

        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let disposition_projection = match history_identity_disposition_column(&conn)
            .map_err(|error| schema_migration_error(&error))?
        {
            HistoryIdentityDispositionColumn::LegacySummaryAttached => "authority.summary_attached",
            HistoryIdentityDispositionColumn::HistoryDisposition => "authority.history_disposition",
        };
        let query = format!(
            "SELECT summary.attempt_id, summary.execution_id,
                    summary.parent_attempt_id, summary.ordinal, summary.task_id,
                    summary.workflow, summary.task_class, summary.surface, summary.policy,
                    summary.workload_fingerprint, summary.workload_fingerprint_complete,
                    summary.started_ms, summary.pinned, summary.reservation_json,
                    authority.attempt_id, authority.execution_id, authority.ordinal,
                    authority.task_id, authority.owner_surface, {disposition_projection}
             FROM workflow_attempt_summaries summary
             LEFT JOIN attempt_identities authority
               ON authority.attempt_id=summary.attempt_id
             WHERE summary.task_id=?1
             ORDER BY summary.ordinal DESC, summary.started_ms DESC LIMIT 1"
        );
        let row: Option<PersistedLatestReservation> = conn
            .query_row(&query, rusqlite::params![task.as_str()], |row| {
                Ok(PersistedLatestReservation {
                    attempt_id: row.get(0)?,
                    execution_id: row.get(1)?,
                    parent_attempt_id: row.get(2)?,
                    ordinal: row.get(3)?,
                    task_id: row.get(4)?,
                    workflow: row.get(5)?,
                    task_class: row.get(6)?,
                    surface: row.get(7)?,
                    policy: row.get(8)?,
                    workload_fingerprint: row.get(9)?,
                    workload_fingerprint_complete: row.get(10)?,
                    started_ms: row.get(11)?,
                    pinned: row.get(12)?,
                    reservation_json: row.get(13)?,
                    authority_attempt_id: row.get(14)?,
                    authority_execution_id: row.get(15)?,
                    authority_ordinal: row.get(16)?,
                    authority_task_id: row.get(17)?,
                    authority_surface: row.get(18)?,
                    authority_history_disposition: row.get(19)?,
                })
            })
            .optional()
            .map_err(|error| history_attempt_read_error(&error))?;
        row.map(|row| {
            validate_persisted_reservation(
                PersistedReservationProjection {
                    attempt_id: &row.attempt_id,
                    execution_id: &row.execution_id,
                    parent_attempt_id: row.parent_attempt_id.as_deref(),
                    ordinal: row.ordinal,
                    task_id: row.task_id.as_deref(),
                    workflow: &row.workflow,
                    task_class: &row.task_class,
                    surface: &row.surface,
                    policy: &row.policy,
                    workload_fingerprint: &row.workload_fingerprint,
                    workload_fingerprint_complete: row.workload_fingerprint_complete,
                    started_ms: row.started_ms,
                    pinned: row.pinned,
                    reservation_json: &row.reservation_json,
                    authority_attempt_id: row.authority_attempt_id.as_deref(),
                    authority_execution_id: row.authority_execution_id.as_deref(),
                    authority_ordinal: row.authority_ordinal,
                    authority_task_id: row.authority_task_id.as_deref(),
                    authority_surface: row.authority_surface.as_deref(),
                    authority_history_disposition: row.authority_history_disposition,
                },
                None,
                Some(task),
            )
        })
        .transpose()
    }

    async fn attempt(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<
        Option<bridge_core::workflow_history::AttemptRecord>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            AttemptRecord, AttemptTerminal, LedgerError, LedgerUnavailableReason as R,
        };

        struct PersistedAttempt {
            attempt_id: String,
            execution_id: String,
            parent_attempt_id: Option<String>,
            ordinal: i64,
            task_id: Option<String>,
            workflow: String,
            task_class: String,
            surface: String,
            policy: String,
            workload_fingerprint: String,
            workload_fingerprint_complete: i64,
            started_ms: i64,
            completed_ms: Option<i64>,
            status: String,
            prompt_acceptance: String,
            producer_terminal: String,
            final_message: String,
            process_liveness: String,
            terminal_evidence_capability: String,
            terminal_evidence_version: String,
            terminal_evidence_source: String,
            terminal_evidence_complete: i64,
            telemetry_complete: i64,
            outcome: Option<String>,
            degraded: i64,
            pinned: i64,
            cleanup_pending: i64,
            reservation_json: String,
            terminal_json: Option<String>,
            authority_attempt_id: Option<String>,
            authority_execution_id: Option<String>,
            authority_ordinal: Option<i64>,
            authority_task_id: Option<String>,
            authority_surface: Option<String>,
            authority_history_disposition: Option<i64>,
        }

        let corruption = || LedgerError::new(R::Corruption);
        let persisted_bool = history_persisted_bool;
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let disposition_projection = match history_identity_disposition_column(&conn)
            .map_err(|error| schema_migration_error(&error))?
        {
            HistoryIdentityDispositionColumn::LegacySummaryAttached => "authority.summary_attached",
            HistoryIdentityDispositionColumn::HistoryDisposition => "authority.history_disposition",
        };
        let query = format!(
            "SELECT summary.attempt_id, summary.execution_id,
                    summary.parent_attempt_id, summary.ordinal, summary.task_id,
                    summary.workflow, summary.task_class, summary.surface, summary.policy,
                    summary.workload_fingerprint, summary.workload_fingerprint_complete,
                    summary.started_ms, summary.completed_ms, summary.status,
                    summary.prompt_acceptance, summary.producer_terminal,
                    summary.final_message, summary.process_liveness,
                    summary.terminal_evidence_capability,
                    summary.terminal_evidence_version, summary.terminal_evidence_source,
                    summary.terminal_evidence_complete, summary.telemetry_complete,
                    summary.outcome, summary.degraded, summary.pinned,
                    summary.cleanup_pending,
                    summary.reservation_json, summary.terminal_json,
                    authority.attempt_id, authority.execution_id, authority.ordinal,
                    authority.task_id, authority.owner_surface, {disposition_projection}
             FROM workflow_attempt_summaries summary
             LEFT JOIN attempt_identities authority
               ON authority.attempt_id=summary.attempt_id
             WHERE summary.attempt_id=?1"
        );
        let row: Option<PersistedAttempt> = conn
            .query_row(&query, rusqlite::params![id.as_str()], |row| {
                Ok(PersistedAttempt {
                    attempt_id: row.get(0)?,
                    execution_id: row.get(1)?,
                    parent_attempt_id: row.get(2)?,
                    ordinal: row.get(3)?,
                    task_id: row.get(4)?,
                    workflow: row.get(5)?,
                    task_class: row.get(6)?,
                    surface: row.get(7)?,
                    policy: row.get(8)?,
                    workload_fingerprint: row.get(9)?,
                    workload_fingerprint_complete: row.get(10)?,
                    started_ms: row.get(11)?,
                    completed_ms: row.get(12)?,
                    status: row.get(13)?,
                    prompt_acceptance: row.get(14)?,
                    producer_terminal: row.get(15)?,
                    final_message: row.get(16)?,
                    process_liveness: row.get(17)?,
                    terminal_evidence_capability: row.get(18)?,
                    terminal_evidence_version: row.get(19)?,
                    terminal_evidence_source: row.get(20)?,
                    terminal_evidence_complete: row.get(21)?,
                    telemetry_complete: row.get(22)?,
                    outcome: row.get(23)?,
                    degraded: row.get(24)?,
                    pinned: row.get(25)?,
                    cleanup_pending: row.get(26)?,
                    reservation_json: row.get(27)?,
                    terminal_json: row.get(28)?,
                    authority_attempt_id: row.get(29)?,
                    authority_execution_id: row.get(30)?,
                    authority_ordinal: row.get(31)?,
                    authority_task_id: row.get(32)?,
                    authority_surface: row.get(33)?,
                    authority_history_disposition: row.get(34)?,
                })
            })
            .optional()
            .map_err(|error| history_attempt_read_error(&error))?;
        row.map(|row| {
            let projected_pinned = persisted_bool(row.pinned)?;
            let projected_cleanup_pending = persisted_bool(row.cleanup_pending)?;
            let mut reservation = validate_persisted_reservation(
                PersistedReservationProjection {
                    attempt_id: &row.attempt_id,
                    execution_id: &row.execution_id,
                    parent_attempt_id: row.parent_attempt_id.as_deref(),
                    ordinal: row.ordinal,
                    task_id: row.task_id.as_deref(),
                    workflow: &row.workflow,
                    task_class: &row.task_class,
                    surface: &row.surface,
                    policy: &row.policy,
                    workload_fingerprint: &row.workload_fingerprint,
                    workload_fingerprint_complete: row.workload_fingerprint_complete,
                    started_ms: row.started_ms,
                    pinned: row.pinned,
                    reservation_json: &row.reservation_json,
                    authority_attempt_id: row.authority_attempt_id.as_deref(),
                    authority_execution_id: row.authority_execution_id.as_deref(),
                    authority_ordinal: row.authority_ordinal,
                    authority_task_id: row.authority_task_id.as_deref(),
                    authority_surface: row.authority_surface.as_deref(),
                    authority_history_disposition: row.authority_history_disposition,
                },
                Some(id),
                None,
            )?;

            if !matches!(
                row.prompt_acceptance.as_str(),
                "not_dispatched" | "dispatch_uncertain" | "unknown"
            ) {
                return Err(corruption());
            }
            let projected_prompt_acceptance =
                bridge_core::workflow_history::conservative_prompt_acceptance(
                    &reservation.prompt_acceptance,
                    &row.prompt_acceptance,
                )
                .map_err(|_| corruption())?;
            if projected_prompt_acceptance != row.prompt_acceptance {
                return Err(corruption());
            }
            if row.status == "active"
                && reservation.prompt_acceptance != row.prompt_acceptance
                && row.prompt_acceptance != "dispatch_uncertain"
            {
                return Err(corruption());
            }
            let terminal = row
                .terminal_json
                .as_deref()
                .map(|value| {
                    serde_json::from_str::<AttemptTerminal>(value).map_err(|_| corruption())
                })
                .transpose()?;
            let legacy_conservative_prompt_projection = matches!(
                (row.status.as_str(), terminal.as_ref()),
                ("terminal", Some(terminal))
                    if row.prompt_acceptance == "not_dispatched"
                        && terminal.prompt_acceptance == "unknown"
                        && terminal.terminal_reason == "prompt_barrier_failed"
                        && matches!(terminal.outcome.as_str(), "failed" | "interrupted")
                        && terminal.producer_terminal == "unknown"
                        && terminal.final_message == "unknown"
                        && terminal.process_liveness == "unknown"
                        && terminal.terminal_evidence_capability == "unsupported"
                        && terminal.terminal_evidence_version == "none"
                        && terminal.terminal_evidence_source == "none"
                        && !terminal.terminal_evidence_complete
                        && terminal.degraded
                        && !terminal.telemetry_complete
            );
            // Prompt state may advance conservatively from the immutable
            // reservation snapshot, but the projected column may never erase
            // evidence from it. The one legacy seed shape above predates the
            // projected prompt-column update after a failed dispatch barrier;
            // exact reads conservatively expose its immutable terminal value.
            reservation.prompt_acceptance = if legacy_conservative_prompt_projection {
                "unknown".to_owned()
            } else {
                row.prompt_acceptance.clone()
            };
            reservation.pinned = projected_pinned;
            reservation.validate().map_err(|_| corruption())?;
            match (row.status.as_str(), terminal.as_ref()) {
                ("active", None) => {
                    if projected_cleanup_pending
                        || row.completed_ms.is_some()
                        || row.outcome.is_some()
                        || row.producer_terminal != "unknown"
                        || row.final_message != "unknown"
                        || row.process_liveness != "unknown"
                        || row.terminal_evidence_capability != "unsupported"
                        || row.terminal_evidence_version != "none"
                        || row.terminal_evidence_source != "none"
                        || persisted_bool(row.terminal_evidence_complete)?
                        || persisted_bool(row.telemetry_complete)?
                        || persisted_bool(row.degraded)?
                    {
                        return Err(corruption());
                    }
                }
                ("terminal", Some(terminal)) => {
                    terminal.validate().map_err(|_| corruption())?;
                    if projected_cleanup_pending != (terminal.cleanup_disposition == "pending")
                        || row.completed_ms != Some(terminal.completed_ms)
                        || row.outcome.as_deref() != Some(terminal.outcome.as_str())
                        || persisted_bool(row.degraded)? != terminal.degraded
                        || row.producer_terminal != terminal.producer_terminal
                        || row.final_message != terminal.final_message
                        || row.process_liveness != terminal.process_liveness
                        || row.terminal_evidence_capability != terminal.terminal_evidence_capability
                        || row.terminal_evidence_version != terminal.terminal_evidence_version
                        || row.terminal_evidence_source != terminal.terminal_evidence_source
                        || persisted_bool(row.terminal_evidence_complete)?
                            != terminal.terminal_evidence_complete
                        || persisted_bool(row.telemetry_complete)? != terminal.telemetry_complete
                        || (row.prompt_acceptance != terminal.prompt_acceptance
                            && !legacy_conservative_prompt_projection)
                    {
                        return Err(corruption());
                    }
                }
                _ => return Err(corruption()),
            }
            let terminal = terminal.map(|terminal| {
                bridge_core::workflow_history::compatibility_project_terminal(
                    reservation.surface,
                    &terminal,
                )
                .into_owned()
            });

            Ok(AttemptRecord {
                reservation,
                terminal,
            })
        })
        .transpose()
    }

    async fn completed_between(
        &self,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<
        Vec<bridge_core::workflow_history::CompletedAttempt>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            CompletedAttempt, LedgerError, LedgerUnavailableReason as R,
        };
        if start_ms < 0 || end_ms < start_ms {
            return Err(LedgerError::new(R::Schema));
        }
        struct PersistedCompleted {
            attempt_id: String,
            execution_id: String,
            parent_attempt_id: Option<String>,
            ordinal: i64,
            task_id: Option<String>,
            workflow: String,
            task_class: String,
            surface: String,
            policy: String,
            workload_fingerprint: String,
            workload_fingerprint_complete: i64,
            started_ms: i64,
            pinned: i64,
            cleanup_pending: i64,
            reservation_json: String,
            terminal_json: String,
            completed_ms: i64,
            outcome: String,
            degraded: i64,
            prompt_acceptance: String,
            producer_terminal: String,
            final_message: String,
            process_liveness: String,
            terminal_evidence_capability: String,
            terminal_evidence_version: String,
            terminal_evidence_source: String,
            terminal_evidence_complete: i64,
            telemetry_complete: i64,
            authority_attempt_id: Option<String>,
            authority_execution_id: Option<String>,
            authority_ordinal: Option<i64>,
            authority_task_id: Option<String>,
            authority_surface: Option<String>,
            authority_history_disposition: Option<i64>,
        }

        let corruption = || LedgerError::new(R::Corruption);
        let persisted_bool = |value| -> Result<bool, LedgerError> {
            match value {
                0 => Ok(false),
                1 => Ok(true),
                _ => Err(corruption()),
            }
        };
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let disposition_projection = match history_identity_disposition_column(&conn)
            .map_err(|error| schema_migration_error(&error))?
        {
            HistoryIdentityDispositionColumn::LegacySummaryAttached => "authority.summary_attached",
            HistoryIdentityDispositionColumn::HistoryDisposition => "authority.history_disposition",
        };
        // Keep this statement and its rows alive through validation and
        // compatibility projection so retention cannot split selection from
        // decoding across SQLite snapshots.
        let query = format!(
            "SELECT summary.attempt_id, summary.execution_id,
                    summary.parent_attempt_id, summary.ordinal, summary.task_id,
                    summary.workflow, summary.task_class, summary.surface, summary.policy,
                    summary.workload_fingerprint, summary.workload_fingerprint_complete,
                    summary.started_ms, summary.pinned, summary.cleanup_pending,
                    summary.reservation_json, summary.terminal_json,
                    summary.completed_ms, summary.outcome,
                    summary.degraded, summary.prompt_acceptance, summary.producer_terminal,
                    summary.final_message, summary.process_liveness,
                    summary.terminal_evidence_capability,
                    summary.terminal_evidence_version, summary.terminal_evidence_source,
                    summary.terminal_evidence_complete, summary.telemetry_complete,
                    authority.attempt_id, authority.execution_id, authority.ordinal,
                    authority.task_id, authority.owner_surface, {disposition_projection}
             FROM workflow_attempt_summaries summary
             LEFT JOIN attempt_identities authority
               ON authority.attempt_id=summary.attempt_id
             WHERE summary.status='terminal'
               AND summary.completed_ms>=?1 AND summary.completed_ms<=?2
             ORDER BY summary.completed_ms, summary.attempt_id"
        );
        let mut stmt = conn
            .prepare(&query)
            .map_err(|error| history_migration_error(&error))?;
        let rows = stmt
            .query_map(rusqlite::params![start_ms, end_ms], |row| {
                Ok(PersistedCompleted {
                    attempt_id: row.get(0)?,
                    execution_id: row.get(1)?,
                    parent_attempt_id: row.get(2)?,
                    ordinal: row.get(3)?,
                    task_id: row.get(4)?,
                    workflow: row.get(5)?,
                    task_class: row.get(6)?,
                    surface: row.get(7)?,
                    policy: row.get(8)?,
                    workload_fingerprint: row.get(9)?,
                    workload_fingerprint_complete: row.get(10)?,
                    started_ms: row.get(11)?,
                    pinned: row.get(12)?,
                    cleanup_pending: row.get(13)?,
                    reservation_json: row.get(14)?,
                    terminal_json: row.get(15)?,
                    completed_ms: row.get(16)?,
                    outcome: row.get(17)?,
                    degraded: row.get(18)?,
                    prompt_acceptance: row.get(19)?,
                    producer_terminal: row.get(20)?,
                    final_message: row.get(21)?,
                    process_liveness: row.get(22)?,
                    terminal_evidence_capability: row.get(23)?,
                    terminal_evidence_version: row.get(24)?,
                    terminal_evidence_source: row.get(25)?,
                    terminal_evidence_complete: row.get(26)?,
                    telemetry_complete: row.get(27)?,
                    authority_attempt_id: row.get(28)?,
                    authority_execution_id: row.get(29)?,
                    authority_ordinal: row.get(30)?,
                    authority_task_id: row.get(31)?,
                    authority_surface: row.get(32)?,
                    authority_history_disposition: row.get(33)?,
                })
            })
            .map_err(|error| history_migration_error(&error))?;

        let mut out = Vec::new();
        for row in rows {
            let row = row.map_err(|error| history_attempt_read_error(&error))?;
            let mut reservation = validate_persisted_reservation(
                PersistedReservationProjection {
                    attempt_id: &row.attempt_id,
                    execution_id: &row.execution_id,
                    parent_attempt_id: row.parent_attempt_id.as_deref(),
                    ordinal: row.ordinal,
                    task_id: row.task_id.as_deref(),
                    workflow: &row.workflow,
                    task_class: &row.task_class,
                    surface: &row.surface,
                    policy: &row.policy,
                    workload_fingerprint: &row.workload_fingerprint,
                    workload_fingerprint_complete: row.workload_fingerprint_complete,
                    started_ms: row.started_ms,
                    pinned: row.pinned,
                    reservation_json: &row.reservation_json,
                    authority_attempt_id: row.authority_attempt_id.as_deref(),
                    authority_execution_id: row.authority_execution_id.as_deref(),
                    authority_ordinal: row.authority_ordinal,
                    authority_task_id: row.authority_task_id.as_deref(),
                    authority_surface: row.authority_surface.as_deref(),
                    authority_history_disposition: row.authority_history_disposition,
                },
                None,
                None,
            )?;
            let projected_prompt_acceptance =
                bridge_core::workflow_history::conservative_prompt_acceptance(
                    &reservation.prompt_acceptance,
                    &row.prompt_acceptance,
                )
                .map_err(|_| corruption())?;
            if projected_prompt_acceptance != row.prompt_acceptance {
                return Err(corruption());
            }

            let terminal = serde_json::from_str::<bridge_core::workflow_history::AttemptTerminal>(
                &row.terminal_json,
            )
            .map_err(|_| corruption())?;
            terminal.validate().map_err(|_| corruption())?;
            if persisted_bool(row.cleanup_pending)? != (terminal.cleanup_disposition == "pending") {
                return Err(corruption());
            }

            let legacy_conservative_prompt_projection = row.prompt_acceptance == "not_dispatched"
                && terminal.prompt_acceptance == "unknown"
                && terminal.terminal_reason == "prompt_barrier_failed"
                && matches!(terminal.outcome.as_str(), "failed" | "interrupted")
                && terminal.producer_terminal == "unknown"
                && terminal.final_message == "unknown"
                && terminal.process_liveness == "unknown"
                && terminal.terminal_evidence_capability == "unsupported"
                && terminal.terminal_evidence_version == "none"
                && terminal.terminal_evidence_source == "none"
                && !terminal.terminal_evidence_complete
                && terminal.degraded
                && !terminal.telemetry_complete;
            if row.surface != reservation.surface.as_str()
                || row.completed_ms != terminal.completed_ms
                || row.outcome != terminal.outcome
                || persisted_bool(row.degraded)? != terminal.degraded
                || row.producer_terminal != terminal.producer_terminal
                || row.final_message != terminal.final_message
                || row.process_liveness != terminal.process_liveness
                || row.terminal_evidence_capability != terminal.terminal_evidence_capability
                || row.terminal_evidence_version != terminal.terminal_evidence_version
                || row.terminal_evidence_source != terminal.terminal_evidence_source
                || persisted_bool(row.terminal_evidence_complete)?
                    != terminal.terminal_evidence_complete
                || persisted_bool(row.telemetry_complete)? != terminal.telemetry_complete
                || (row.prompt_acceptance != terminal.prompt_acceptance
                    && !legacy_conservative_prompt_projection)
            {
                return Err(corruption());
            }
            reservation.prompt_acceptance = if legacy_conservative_prompt_projection {
                "unknown".to_owned()
            } else {
                row.prompt_acceptance
            };
            reservation.validate().map_err(|_| corruption())?;

            let completed = CompletedAttempt {
                reservation,
                terminal,
            };
            out.push(
                bridge_core::workflow_history::compatibility_project_completed(&completed)
                    .into_owned(),
            );
        }
        Ok(out)
    }
}

/// Purely select the owner-private history path used when no configured store exists.
pub fn select_platform_history(
) -> Result<PlatformHistorySelection, bridge_core::workflow_history::LedgerError> {
    Ok(PlatformHistorySelection {
        path: bridge_core::platform_state::platform_state_dir()?.join("workflow-history.sqlite"),
    })
}

/// Compatibility/read-only path API. Selection alone never bootstraps.
pub fn platform_history_path(
) -> Result<std::path::PathBuf, bridge_core::workflow_history::LedgerError> {
    select_platform_history().map(|selection| selection.path)
}

fn preflight_platform_history_physical_limit(
    path: &std::path::Path,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{
        LedgerError, LedgerUnavailableReason as R, MAX_CHARGED_BYTES,
    };

    fn regular_file_len(
        path: &std::path::Path,
    ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(LedgerError::new(R::Open));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.nlink() != 1 {
                        return Err(LedgerError::new(R::Open));
                    }
                }
                Ok(metadata.len())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(history_io_error_with_permission(
                &error,
                R::Io,
                R::Permission,
            )),
        }
    }

    let main_bytes = regular_file_len(path)?;
    let mut aggregate_bytes = main_bytes;
    for suffix in ["-wal", "-journal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        aggregate_bytes =
            aggregate_bytes.saturating_add(regular_file_len(std::path::Path::new(&sidecar))?);
    }
    let main_budget = MAX_CHARGED_BYTES
        .checked_sub(HISTORY_SIDECAR_HEADROOM_BYTES)
        .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
    if main_bytes > main_budget
        || aggregate_bytes.saturating_add(HISTORY_DISK_TRANSACTION_HEADROOM_BYTES)
            > MAX_CHARGED_BYTES
    {
        return Err(LedgerError::new(R::CapacityProtected));
    }
    if main_bytes == 0 {
        return Ok(());
    }

    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    let page_size: i64 = connection
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map_err(|error| history_error(&error))?;
    let page_count: i64 = connection
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(|error| history_error(&error))?;
    let page_size = u64::try_from(page_size).map_err(|_| LedgerError::new(R::Corruption))?;
    let page_count = u64::try_from(page_count).map_err(|_| LedgerError::new(R::Corruption))?;
    if page_size == 0 {
        return Err(LedgerError::new(R::Corruption));
    }
    if page_count > main_budget / page_size {
        return Err(LedgerError::new(R::CapacityProtected));
    }
    Ok(())
}

// A disk-backed SQLite transaction can copy every main-database page into its
// rollback journal. Keep the main database below 56 MiB and retain a separate
// 68 MiB per-transaction reserve (plus 4 MiB for journal framing), so even a
// whole-database rewrite cannot cross the aggregate 128 MiB ceiling.
const HISTORY_SIDECAR_HEADROOM_BYTES: u64 = 72 * 1024 * 1024;
const HISTORY_DISK_TRANSACTION_HEADROOM_BYTES: u64 = 68 * 1024 * 1024;

impl SqliteStore {
    /// Apply the main-database page ceiling before schema migration or any
    /// history mutation. Aggregate filesystem admission additionally accounts
    /// for every live WAL/journal/SHM sidecar.
    fn configure_history_page_limit(
        &self,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, MAX_CHARGED_BYTES,
        };
        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Ok(());
        }
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let page_count: i64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let page_size = u64::try_from(page_size).map_err(|_| LedgerError::new(R::Corruption))?;
        let page_count = u64::try_from(page_count).map_err(|_| LedgerError::new(R::Corruption))?;
        if page_size == 0 {
            return Err(LedgerError::new(R::Corruption));
        }
        let main_budget = MAX_CHARGED_BYTES
            .checked_sub(HISTORY_SIDECAR_HEADROOM_BYTES)
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        let max_pages = main_budget / page_size;
        if max_pages == 0 || page_count > max_pages {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        // Refuse before a legacy WAL checkpoint or journal-mode transition can
        // temporarily expand an already near-boundary allocation.
        if !self.history_growth_fits(&conn, 0)? {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        let applied: i64 = conn
            .query_row(&format!("PRAGMA max_page_count = {max_pages}"), [], |row| {
                row.get(0)
            })
            .map_err(|error| history_error(&error))?;
        let applied = u64::try_from(applied).map_err(|_| LedgerError::new(R::Corruption))?;
        if applied > max_pages {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        Ok(())
    }

    /// Apply platform-only rollback-journal policy only after the durable
    /// platform/migrating marker and schema transaction have committed.
    fn configure_history_physical_limit(
        &self,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Ok(());
        }
        self.configure_history_page_limit()?;
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        // A live reader can prevent WAL checkpointing while later writers keep
        // appending frames, so WAL plus max_page_count is not a hard physical
        // bound. Rollback journals serialize writers and contain at most one
        // before-image per main-database page. Disabling cache spill keeps the
        // corresponding write set bounded until the commit boundary.
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode = TRUNCATE", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        if !matches!(journal_mode.as_str(), "delete" | "truncate" | "persist") {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA cache_spill = OFF;
             PRAGMA journal_size_limit = 0;",
        )
        .map_err(|error| history_error(&error))?;
        drop(conn);
        self.checkpoint_and_verify_history_size()?;
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        if !self.history_growth_fits(&conn, 0)? {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        Ok(())
    }

    fn checkpoint_and_verify_history_size(
        &self,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, MAX_CHARGED_BYTES,
        };
        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Ok(());
        }
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let (busy, _, _): (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|error| history_error(&error))?;
        if busy != 0 {
            return Err(LedgerError::new(R::Locked));
        }
        drop(conn);
        if self.checked_history_file_bytes()? > MAX_CHARGED_BYTES {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        Ok(())
    }

    /// The transaction is already durable, so a checkpoint failure must not be
    /// reported as a failed mutation. The next serialized mutation performs a
    /// strict preflight checkpoint before it can write again.
    fn checkpoint_after_committed_history_mutation(&self, operation: &str) {
        if let Err(error) = self.checkpoint_and_verify_history_size() {
            tracing::warn!(
                operation,
                reason = error.reason.as_str(),
                "history mutation committed; post-commit checkpoint deferred"
            );
        }
    }
}

#[cfg(test)]
#[path = "sqlite_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "sqlite_r2f0a_history_tests.rs"]
mod r2f0a_history_tests;
