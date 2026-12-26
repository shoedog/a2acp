#[cfg(test)]
use super::*;

#[cfg(test)]
pub(super) const HISTORY_TEST_HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) struct HistoryPrevalidationPauseHook {
    pub(super) reached: std::sync::mpsc::Sender<()>,
    pub(super) proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) static HISTORY_PREVALIDATION_PAUSE_HOOKS: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, HistoryPrevalidationPauseHook>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn history_prevalidation_pause(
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
pub(super) enum HistoryFileOpenPausePoint {
    AfterInitialExistingNotFound,
    BeforeExclusiveCreate,
    BeforeExistingReopen,
    BeforeFdValidation,
    AfterFdValidation,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) struct HistoryFileOpenPauseHook {
    pub(super) point: HistoryFileOpenPausePoint,
    pub(super) reached: std::sync::mpsc::Sender<()>,
    pub(super) proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HistoryFileOpenObservedOutcome {
    Opened,
    Errno(i32),
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HistoryFileOpenObservation {
    pub(super) state: HistoryFileOpenState,
    pub(super) ordinal: usize,
    pub(super) actual_syscall: bool,
    pub(super) outcome: HistoryFileOpenObservedOutcome,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Default)]
pub(super) struct HistoryFileOpenTestControl {
    pub(super) injections: std::collections::VecDeque<(HistoryFileOpenState, i32)>,
    pub(super) pauses: std::collections::VecDeque<HistoryFileOpenPauseHook>,
    pub(super) observations: Vec<HistoryFileOpenObservation>,
    pub(super) actual_syscalls: usize,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) static HISTORY_FILE_OPEN_TEST_CONTROLS: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, HistoryFileOpenTestControl>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn history_file_open_pause(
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
pub(super) fn history_file_open_injected_errno(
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
pub(super) fn history_file_open_record(
    path: &std::path::Path,
    observation: HistoryFileOpenObservation,
) {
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
pub(super) enum HistoryParentProofFailpoint {
    AfterValidatedCreate,
    BeforeUnlink,
    Random,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Default)]
pub(super) struct HistoryParentProofTestHooks {
    pub(super) failpoint: Option<HistoryParentProofFailpoint>,
    pub(super) random_names: std::collections::VecDeque<[u8; 32]>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
std::thread_local! {
    pub(super) static HISTORY_PARENT_PROOF_TEST_HOOKS: std::cell::RefCell<HistoryParentProofTestHooks> =
        std::cell::RefCell::new(HistoryParentProofTestHooks::default());
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn history_parent_proof_failpoint(kind: HistoryParentProofFailpoint) -> bool {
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
pub(super) enum PlatformBootstrapFailpoint {
    HostileEexist,
    IdentityMismatch,
    UnexpectedIo,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlatformBootstrapPausePoint {
    BeforeMkdir(usize),
    AfterMkdir(usize),
    AfterBootstrap,
    BeforeHandoff,
    BeforeHandoffParentCheck(usize),
    BeforeHandoffChildLookup(usize),
    AfterHandoffChildOpen(usize),
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) struct PlatformBootstrapPauseHook {
    pub(super) path: std::path::PathBuf,
    pub(super) point: PlatformBootstrapPausePoint,
    pub(super) reached: std::sync::mpsc::Sender<()>,
    pub(super) proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) static PLATFORM_BOOTSTRAP_PAUSE_HOOK: std::sync::OnceLock<
    Mutex<Option<PlatformBootstrapPauseHook>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) static PLATFORM_BOOTSTRAP_MKDIR_OUTCOMES: std::sync::OnceLock<
    Mutex<HashMap<std::path::PathBuf, (usize, usize)>>,
> = std::sync::OnceLock::new();

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn platform_bootstrap_pause(path: &std::path::Path, point: PlatformBootstrapPausePoint) {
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
pub(super) fn platform_bootstrap_record_mkdir(path: &std::path::Path, created: bool) {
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
    pub(super) static PLATFORM_BOOTSTRAP_FAILPOINT: std::cell::Cell<Option<PlatformBootstrapFailpoint>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn platform_bootstrap_failpoint(kind: PlatformBootstrapFailpoint) -> bool {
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
pub(super) static HISTORY_ATTEMPT_ZERO_LINK_PROOFS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(super) struct PlatformOpenRaceHook {
    pub(super) path: std::path::PathBuf,
    pub(super) reached: std::sync::mpsc::Sender<()>,
    pub(super) proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct PlatformOpenTestHooks {
    pub(super) after_initial_probe: Option<PlatformOpenRaceHook>,
    pub(super) while_untagged_under_schema_lock: Option<PlatformOpenRaceHook>,
    pub(super) after_migrating_before_ready: Option<PlatformOpenRaceHook>,
    pub(super) would_block: Option<(std::path::PathBuf, std::sync::mpsc::Sender<()>)>,
    pub(super) fail_before_migrating_commit: Option<std::path::PathBuf>,
    pub(super) fail_after_physical_verification: Option<std::path::PathBuf>,
}

#[cfg(test)]
pub(super) static PLATFORM_OPEN_TEST_HOOKS: std::sync::OnceLock<Mutex<PlatformOpenTestHooks>> =
    std::sync::OnceLock::new();

#[cfg(test)]
pub(super) static CONFIGURED_MIGRATION_FAIL_BEFORE_COMMIT: std::sync::OnceLock<
    Mutex<Option<std::path::PathBuf>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub(super) fn configured_migration_fail_before_commit(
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
pub(super) enum HistoryTransactionPausePoint {
    Reserve,
    SetPinned,
}

#[cfg(test)]
pub(super) struct HistoryTransactionPauseHook {
    pub(super) path: std::path::PathBuf,
    pub(super) point: HistoryTransactionPausePoint,
    pub(super) reached: std::sync::mpsc::Sender<()>,
    pub(super) proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
pub(super) static HISTORY_TRANSACTION_PAUSE_HOOK: std::sync::OnceLock<
    Mutex<Option<HistoryTransactionPauseHook>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub(super) struct HistoryAdmissionContentionHook {
    pub(super) path: std::path::PathBuf,
    pub(super) reached: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
pub(super) static HISTORY_ADMISSION_CONTENTION_HOOK: std::sync::OnceLock<
    Mutex<Option<HistoryAdmissionContentionHook>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub(super) fn history_admission_contention_observed(path: Option<&std::path::Path>) {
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
pub(super) fn history_transaction_pause(
    path: Option<&std::path::Path>,
    point: HistoryTransactionPausePoint,
) {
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
pub(super) fn platform_open_after_initial_probe(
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
pub(super) enum PlatformOpenPausePoint {
    WhileUntaggedUnderSchemaLock,
    AfterMigratingBeforeReady,
}

#[cfg(test)]
pub(super) fn platform_open_pause(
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
pub(super) fn platform_open_would_block(path: &std::path::Path) {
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
pub(super) fn platform_open_fail_before_migrating_commit(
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
pub(super) fn platform_open_fail_after_physical_verification(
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
pub(super) struct TaggedValidationSnapshotHook {
    pub(super) reached: std::sync::mpsc::Sender<()>,
    pub(super) proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
std::thread_local! {
    pub(super) static TAGGED_VALIDATION_SNAPSHOT_HOOK: std::cell::RefCell<Option<TaggedValidationSnapshotHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn tagged_validation_after_metadata() {
    TAGGED_VALIDATION_SNAPSHOT_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook.reached.send(()).unwrap();
            hook.proceed.recv().unwrap();
        }
    });
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum HistoryMutationFailpointKind {
    AdmissionCapacity,
    AdmissionIo,
    RetentionIo,
    TerminalSqliteFull,
    RecoveryIo,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct HistoryMutationFailpoint {
    pub(super) path: std::path::PathBuf,
    pub(super) attempt_id: String,
    pub(super) kind: HistoryMutationFailpointKind,
}

#[cfg(test)]
pub(super) static HISTORY_MUTATION_FAILPOINTS: std::sync::OnceLock<
    Mutex<HashSet<HistoryMutationFailpoint>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
std::thread_local! {
    pub(super) static CONFIGURED_V2_ADMISSION_PHASE: std::cell::RefCell<&'static str> =
        const { std::cell::RefCell::new("not_started") };
}

pub(super) fn note_configured_v2_admission_phase(phase: &'static str) {
    #[cfg(test)]
    CONFIGURED_V2_ADMISSION_PHASE.with(|slot| *slot.borrow_mut() = phase);
    #[cfg(not(test))]
    let _ = phase;
}

#[cfg(test)]
pub(super) fn configured_v2_admission_phase() -> &'static str {
    CONFIGURED_V2_ADMISSION_PHASE.with(|slot| *slot.borrow())
}

#[cfg(test)]
pub(super) fn history_mutation_failpoint(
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
