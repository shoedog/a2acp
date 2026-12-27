use super::*;
use bridge_core::workflow_history::{
    AttemptReservation, AttemptTerminal, DirectAttemptBarrier, ExecutionSurface, NodeCounts,
    TerminalWrite, WorkflowHistoryStore,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn selected_history(path: std::path::PathBuf) -> PlatformHistorySelection {
    PlatformHistorySelection { path }
}

fn assert_plain_error(
    error: bridge_core::workflow_history::LedgerError,
    reason: bridge_core::workflow_history::LedgerUnavailableReason,
) {
    assert_eq!(error.reason, reason);
    assert_eq!(error.sqlite_primary_code, None);
    assert_eq!(error.sqlite_extended_code, None);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_canonical_history_path(store: SqliteStore, expected: &std::path::Path) {
    assert_eq!(
        store.history_path.as_deref(),
        Some(expected),
        "a file-backed history opener must retain the canonical parent spelling"
    );
    drop(store);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
static PLATFORM_BOOTSTRAP_TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Singleton platform-open hook slots require test-level serialization under default-parallel runs.
static PLATFORM_OPEN_TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PlatformPauseGuard {
    path: std::path::PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for PlatformPauseGuard {
    fn drop(&mut self) {
        if let Some(slot) = PLATFORM_BOOTSTRAP_PAUSE_HOOK.get() {
            let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.as_ref().is_some_and(|hook| hook.path == self.path) {
                *slot = None;
            }
        }
        if let Some(outcomes) = PLATFORM_BOOTSTRAP_MKDIR_OUTCOMES.get() {
            outcomes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.path);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct HistoryPrevalidationPauseGuard {
    path: std::path::PathBuf,
    release: std::sync::mpsc::Sender<()>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for HistoryPrevalidationPauseGuard {
    fn drop(&mut self) {
        if let Some(hooks) = HISTORY_PREVALIDATION_PAUSE_HOOKS.get() {
            hooks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.path);
        }
        let _ = self.release.send(());
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn arm_history_prevalidation_pause(
    path: &std::path::Path,
) -> (
    HistoryPrevalidationPauseGuard,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let mut hooks = HISTORY_PREVALIDATION_PAUSE_HOOKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        !hooks.contains_key(path),
        "a same-path prevalidation pause is already armed"
    );
    hooks.insert(
        path.to_path_buf(),
        HistoryPrevalidationPauseHook {
            reached: reached_tx,
            proceed: proceed_rx,
        },
    );
    drop(hooks);
    (
        HistoryPrevalidationPauseGuard {
            path: path.to_path_buf(),
            release: proceed_tx.clone(),
        },
        reached_rx,
        proceed_tx,
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct HistoryFileOpenControlGuard {
    path: std::path::PathBuf,
    releases: Vec<std::sync::mpsc::Sender<()>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for HistoryFileOpenControlGuard {
    fn drop(&mut self) {
        if let Some(controls) = HISTORY_FILE_OPEN_TEST_CONTROLS.get() {
            controls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.path);
        }
        for release in &self.releases {
            let _ = release.send(());
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
type HistoryFileOpenPauseHandles = (
    Vec<std::sync::mpsc::Receiver<()>>,
    Vec<std::sync::mpsc::Sender<()>>,
);

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn arm_history_file_open_control(
    path: &std::path::Path,
    injections: &[(HistoryFileOpenState, i32)],
    pauses: &[HistoryFileOpenPausePoint],
) -> (HistoryFileOpenControlGuard, HistoryFileOpenPauseHandles) {
    let mut pause_hooks = std::collections::VecDeque::new();
    let mut reached = Vec::new();
    let mut proceed = Vec::new();
    for point in pauses {
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        pause_hooks.push_back(HistoryFileOpenPauseHook {
            point: *point,
            reached: reached_tx,
            proceed: proceed_rx,
        });
        reached.push(reached_rx);
        proceed.push(proceed_tx);
    }
    let control = HistoryFileOpenTestControl {
        injections: injections.iter().copied().collect(),
        pauses: pause_hooks,
        observations: Vec::new(),
        actual_syscalls: 0,
    };
    let mut controls = HISTORY_FILE_OPEN_TEST_CONTROLS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        !controls.contains_key(path),
        "a same-path history-file-open control is already armed"
    );
    controls.insert(path.to_path_buf(), control);
    drop(controls);
    (
        HistoryFileOpenControlGuard {
            path: path.to_path_buf(),
            releases: proceed.clone(),
        },
        (reached, proceed),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn history_file_open_observations(
    path: &std::path::Path,
) -> (Vec<HistoryFileOpenObservation>, usize) {
    let controls = HISTORY_FILE_OPEN_TEST_CONTROLS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let control = controls
        .get(path)
        .expect("history-file-open control must remain armed");
    (control.observations.clone(), control.actual_syscalls)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PlatformOpenControlGuard {
    path: std::path::PathBuf,
    releases: Vec<std::sync::mpsc::Sender<()>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for PlatformOpenControlGuard {
    fn drop(&mut self) {
        if let Some(hooks) = PLATFORM_OPEN_TEST_HOOKS.get() {
            let mut hooks = hooks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if hooks
                .after_initial_probe
                .as_ref()
                .is_some_and(|hook| hook.path == self.path)
            {
                hooks.after_initial_probe = None;
            }
            if hooks
                .while_untagged_under_schema_lock
                .as_ref()
                .is_some_and(|hook| hook.path == self.path)
            {
                hooks.while_untagged_under_schema_lock = None;
            }
            if hooks
                .after_migrating_before_ready
                .as_ref()
                .is_some_and(|hook| hook.path == self.path)
            {
                hooks.after_migrating_before_ready = None;
            }
            if hooks
                .would_block
                .as_ref()
                .is_some_and(|(path, _)| path == &self.path)
            {
                hooks.would_block = None;
            }
        }
        for release in &self.releases {
            let _ = release.send(());
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn arm_platform_open_after_initial_probe(
    path: &std::path::Path,
) -> (
    PlatformOpenControlGuard,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let mut hooks = PLATFORM_OPEN_TEST_HOOKS
        .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(
        hooks.after_initial_probe.is_none(),
        "an after-initial-probe hook leaked"
    );
    hooks.after_initial_probe = Some(PlatformOpenRaceHook {
        path: path.to_path_buf(),
        reached: reached_tx,
        proceed: proceed_rx,
    });
    drop(hooks);
    (
        PlatformOpenControlGuard {
            path: path.to_path_buf(),
            releases: vec![proceed_tx.clone()],
        },
        reached_rx,
        proceed_tx,
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
type PlatformOpenControlHandles = (
    PlatformOpenControlGuard,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn arm_platform_open_control(
    path: &std::path::Path,
    pause: PlatformOpenPausePoint,
) -> PlatformOpenControlHandles {
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
    let hook = PlatformOpenRaceHook {
        path: path.to_path_buf(),
        reached: reached_tx,
        proceed: proceed_rx,
    };
    let mut hooks = PLATFORM_OPEN_TEST_HOOKS
        .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let slot = match pause {
        PlatformOpenPausePoint::WhileUntaggedUnderSchemaLock => {
            &mut hooks.while_untagged_under_schema_lock
        }
        PlatformOpenPausePoint::AfterMigratingBeforeReady => {
            &mut hooks.after_migrating_before_ready
        }
    };
    assert!(slot.is_none(), "a platform-open pause hook leaked");
    *slot = Some(hook);
    assert!(hooks.would_block.is_none(), "a would-block hook leaked");
    hooks.would_block = Some((path.to_path_buf(), blocked_tx));
    drop(hooks);
    (
        PlatformOpenControlGuard {
            path: path.to_path_buf(),
            releases: vec![proceed_tx.clone()],
        },
        reached_rx,
        proceed_tx,
        blocked_rx,
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn arm_platform_pause(
    path: &std::path::Path,
    point: PlatformBootstrapPausePoint,
) -> (
    PlatformPauseGuard,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let mut slot = PLATFORM_BOOTSTRAP_PAUSE_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    assert!(slot.is_none(), "a platform bootstrap pause hook leaked");
    *slot = Some(PlatformBootstrapPauseHook {
        path: path.to_path_buf(),
        point,
        reached: reached_tx,
        proceed: proceed_rx,
    });
    drop(slot);
    (
        PlatformPauseGuard {
            path: path.to_path_buf(),
        },
        reached_rx,
        proceed_tx,
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn canonical_late_hook_path(
    existing_anchor: &std::path::Path,
    state_root: &std::path::Path,
) -> std::path::PathBuf {
    let suffix = state_root
        .strip_prefix(existing_anchor)
        .expect("the state root must be below its caller-owned anchor");
    std::fs::canonicalize(existing_anchor)
        .expect("the caller-owned anchor must exist")
        .join(suffix)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_no_history_artifacts(root: &std::path::Path) {
    fn visit(directory: &std::path::Path) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.contains("workflow-history.sqlite"),
                "store artifact: {name}"
            );
            assert!(
                !name.starts_with(HISTORY_PARENT_PROOF_PREFIX),
                "proof artifact: {name}"
            );
            assert!(
                !name.ends_with(".attempt-locks"),
                "attempt artifact: {name}"
            );
            if metadata.is_dir() {
                visit(&entry.path());
            }
        }
    }
    visit(root);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const REFUSAL_SNAPSHOT_CONTENT_LIMIT: u64 = 1024 * 1024;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, PartialEq, Eq)]
struct RefusalEntrySnapshot {
    relative_path: std::path::PathBuf,
    file_type: &'static str,
    mode: u32,
    owner: u32,
    links: u64,
    length: u64,
    device: u64,
    inode: u64,
    bytes: Option<Vec<u8>>,
    symlink_target: Option<std::path::PathBuf>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, PartialEq, Eq)]
struct RefusalDirectorySnapshot {
    root: std::path::PathBuf,
    entries: Vec<RefusalEntrySnapshot>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, PartialEq, Eq)]
struct RefusalAttemptLocksSnapshot {
    path: RefusalEntrySnapshot,
    entries: Vec<RefusalEntrySnapshot>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, PartialEq, Eq)]
struct RefusalStateSnapshot {
    directories: Vec<RefusalDirectorySnapshot>,
    database_artifacts: Vec<(String, Option<RefusalEntrySnapshot>)>,
    attempt_locks: Option<RefusalAttemptLocksSnapshot>,
    parent_proof_residue: Vec<std::path::PathBuf>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn refusal_entry_snapshot(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Option<RefusalEntrySnapshot> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("snapshot metadata for {}: {error}", path.display()),
    };
    let file_type = metadata.file_type();
    let relative_path = path.strip_prefix(root).unwrap_or(path).to_path_buf();
    let bytes = if file_type.is_file() && metadata.len() <= REFUSAL_SNAPSHOT_CONTENT_LIMIT {
        let mut options = std::fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let mut file = options.open(path).unwrap();
        let descriptor_metadata = file.metadata().unwrap();
        assert_eq!(
            (descriptor_metadata.dev(), descriptor_metadata.ino()),
            (metadata.dev(), metadata.ino()),
            "snapshot regular-file identity changed for {}",
            path.display()
        );
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, metadata.len());
        Some(bytes)
    } else {
        None
    };
    let symlink_target = file_type
        .is_symlink()
        .then(|| std::fs::read_link(path).unwrap());
    Some(RefusalEntrySnapshot {
        relative_path,
        file_type: if file_type.is_file() {
            "regular"
        } else if file_type.is_dir() {
            "directory"
        } else if file_type.is_symlink() {
            "symlink"
        } else {
            "other"
        },
        mode: metadata.mode(),
        owner: metadata.uid(),
        links: metadata.nlink(),
        length: metadata.len(),
        device: metadata.dev(),
        inode: metadata.ino(),
        bytes,
        symlink_target,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn refusal_directory_snapshot(root: &std::path::Path) -> RefusalDirectorySnapshot {
    fn visit(
        root: &std::path::Path,
        directory: &std::path::Path,
        entries: &mut Vec<RefusalEntrySnapshot>,
    ) {
        let mut children = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        children.sort();
        for child in children {
            let entry = refusal_entry_snapshot(root, &child).unwrap();
            let recurse = entry.file_type == "directory";
            entries.push(entry);
            if recurse {
                visit(root, &child, entries);
            }
        }
    }

    let metadata = std::fs::symlink_metadata(root).unwrap();
    assert!(metadata.is_dir(), "protected root must be a directory");
    let mut entries = Vec::new();
    visit(root, root, &mut entries);
    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    RefusalDirectorySnapshot {
        root: root.to_path_buf(),
        entries,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn refusal_state_snapshot(
    database: &std::path::Path,
    protected_directories: &[&std::path::Path],
) -> RefusalStateSnapshot {
    use std::os::unix::ffi::OsStrExt as _;

    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    let mut directories = protected_directories
        .iter()
        .map(|root| refusal_directory_snapshot(root))
        .collect::<Vec<_>>();
    directories.sort_by(|left, right| left.root.cmp(&right.root));

    let artifact_root = database.parent().unwrap();
    let database_artifacts = [
        "",
        "-wal",
        "-shm",
        "-journal",
        ".lock",
        ".schema.lock",
        ".admission.lock",
    ]
    .into_iter()
    .map(|suffix| {
        let path = with_suffix(database, suffix);
        (
            suffix.to_owned(),
            refusal_entry_snapshot(artifact_root, &path),
        )
    })
    .collect::<Vec<_>>();
    assert!(
        database_artifacts[0]
            .1
            .as_ref()
            .is_none_or(|database| { database.file_type != "regular" || database.bytes.is_some() }),
        "refusal fixture database exceeds the exact-content snapshot limit"
    );

    let attempt_path = history_attempt_lock_dir(database);
    let attempt_locks = refusal_entry_snapshot(artifact_root, &attempt_path).map(|path| {
        let entries = if path.file_type == "directory" {
            refusal_directory_snapshot(&attempt_path).entries
        } else {
            Vec::new()
        };
        RefusalAttemptLocksSnapshot { path, entries }
    });

    let prefix = HISTORY_PARENT_PROOF_PREFIX.as_bytes();
    let mut parent_proof_residue = directories
        .iter()
        .flat_map(|directory| &directory.entries)
        .filter(|entry| {
            entry
                .relative_path
                .file_name()
                .is_some_and(|name| name.as_bytes().starts_with(prefix))
        })
        .map(|entry| entry.relative_path.clone())
        .collect::<Vec<_>>();
    parent_proof_residue.sort();

    RefusalStateSnapshot {
        directories,
        database_artifacts,
        attempt_locks,
        parent_proof_residue,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_refusal_state_unchanged(
    before: &RefusalStateSnapshot,
    database: &std::path::Path,
    protected_directories: &[&std::path::Path],
) {
    let after = refusal_state_snapshot(database, protected_directories);
    assert_eq!(&after, before, "refusal changed protected filesystem state");
    assert!(
        after.parent_proof_residue.is_empty(),
        "history parent proof residue survived refusal: {:?}",
        after.parent_proof_residue
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_safe_sqlite_sidecar_observation(entry: &RefusalEntrySnapshot) {
    assert_eq!(
        entry.file_type, "regular",
        "SQLite sidecar changed to an unsafe type"
    );
    assert_eq!(
        entry.owner,
        unsafe { libc::geteuid() },
        "SQLite sidecar is not owned by the effective uid"
    );
    assert_eq!(entry.links, 1, "SQLite sidecar has multiple links");
    assert!(
        entry.symlink_target.is_none(),
        "SQLite sidecar has a symlink target"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sqlite_inspection_allowed_relative_paths(
    database: &std::path::Path,
    protected_root: &std::path::Path,
) -> Vec<std::path::PathBuf> {
    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    fn add_sidecars(
        allowed: &mut Vec<std::path::PathBuf>,
        database: &std::path::Path,
        protected_root: &std::path::Path,
    ) {
        for suffix in ["-wal", "-shm"] {
            if let Ok(relative) = with_suffix(database, suffix).strip_prefix(protected_root) {
                let relative = relative.to_path_buf();
                if !allowed.contains(&relative) {
                    allowed.push(relative);
                }
            }
        }
    }

    let mut allowed = Vec::new();
    add_sidecars(&mut allowed, database, protected_root);

    if let (Some(database_parent), Some(database_name)) = (database.parent(), database.file_name())
    {
        if let (Ok(canonical_database_parent), Ok(canonical_protected_root)) = (
            std::fs::canonicalize(database_parent),
            std::fs::canonicalize(protected_root),
        ) {
            let canonical_database = canonical_database_parent.join(database_name);
            add_sidecars(&mut allowed, &canonical_database, &canonical_protected_root);
        }
    }
    allowed
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_sqlite_inspection_effects_only(
    before: &RefusalStateSnapshot,
    database: &std::path::Path,
    protected_directories: &[&std::path::Path],
) {
    let after = refusal_state_snapshot(database, protected_directories);
    assert_eq!(
        after.directories.len(),
        before.directories.len(),
        "SQLite inspection changed the protected-root set"
    );
    for (before_directory, after_directory) in before.directories.iter().zip(&after.directories) {
        assert_eq!(after_directory.root, before_directory.root);
        let allowed = sqlite_inspection_allowed_relative_paths(database, &before_directory.root);
        for entry in before_directory
            .entries
            .iter()
            .chain(&after_directory.entries)
        {
            if allowed
                .iter()
                .any(|relative| relative == &entry.relative_path)
            {
                assert_safe_sqlite_sidecar_observation(entry);
            }
        }
        let protected_before = before_directory
            .entries
            .iter()
            .filter(|entry| {
                !allowed
                    .iter()
                    .any(|relative| relative == &entry.relative_path)
            })
            .collect::<Vec<_>>();
        let protected_after = after_directory
            .entries
            .iter()
            .filter(|entry| {
                !allowed
                    .iter()
                    .any(|relative| relative == &entry.relative_path)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            protected_after, protected_before,
            "SQLite inspection changed protected filesystem state outside canonical WAL/SHM"
        );
    }

    assert_eq!(
        after.database_artifacts.len(),
        before.database_artifacts.len()
    );
    for ((before_suffix, before_entry), (after_suffix, after_entry)) in before
        .database_artifacts
        .iter()
        .zip(&after.database_artifacts)
    {
        assert_eq!(after_suffix, before_suffix);
        if matches!(before_suffix.as_str(), "-wal" | "-shm") {
            for entry in before_entry.iter().chain(after_entry) {
                assert_safe_sqlite_sidecar_observation(entry);
            }
        } else {
            assert_eq!(
                after_entry, before_entry,
                "SQLite inspection changed protected database artifact {before_suffix}"
            );
        }
    }
    assert_eq!(after.attempt_locks, before.attempt_locks);
    assert_eq!(after.parent_proof_residue, before.parent_proof_residue);
    assert!(
        after.parent_proof_residue.is_empty(),
        "history parent proof residue survived SQLite inspection: {:?}",
        after.parent_proof_residue
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn sqlite_inspection_comparator_allows_only_safe_canonical_wal_and_shm() {
    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("history.sqlite");
    std::fs::write(&database, b"main").unwrap();
    let absent = refusal_state_snapshot(&database, &[directory.path()]);
    let wal = with_suffix(&database, "-wal");
    let shm = with_suffix(&database, "-shm");
    std::fs::write(&wal, b"wal-one").unwrap();
    std::fs::write(&shm, b"shm-one").unwrap();
    assert_sqlite_inspection_effects_only(&absent, &database, &[directory.path()]);

    let present = refusal_state_snapshot(&database, &[directory.path()]);
    std::fs::write(&wal, b"wal-two-longer").unwrap();
    std::fs::write(&shm, b"shm-two-longer").unwrap();
    assert_sqlite_inspection_effects_only(&present, &database, &[directory.path()]);

    let changed = refusal_state_snapshot(&database, &[directory.path()]);
    std::fs::remove_file(&wal).unwrap();
    std::fs::remove_file(&shm).unwrap();
    assert_sqlite_inspection_effects_only(&changed, &database, &[directory.path()]);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn sqlite_inspection_comparator_normalizes_protected_root_alias_without_broadening() {
    use std::os::unix::fs::symlink;

    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    let directory = tempfile::tempdir().unwrap();
    let canonical_ancestor = directory.path().join("canonical");
    let canonical_root = canonical_ancestor.join("protected");
    std::fs::create_dir_all(&canonical_root).unwrap();
    let alias_ancestor = directory.path().join("alias");
    symlink(&canonical_ancestor, &alias_ancestor).unwrap();
    let protected_root = alias_ancestor.join("protected");
    assert!(
        std::fs::symlink_metadata(&protected_root).unwrap().is_dir(),
        "the protected root itself must remain a directory"
    );

    let database = canonical_root.join("history.sqlite");
    std::fs::write(&database, b"main").unwrap();
    let database = std::fs::canonicalize(database).unwrap();
    assert_ne!(
        database.parent().unwrap(),
        protected_root,
        "the fixture needs distinct lexical root spellings"
    );
    assert_eq!(
        std::fs::canonicalize(&protected_root).unwrap(),
        database.parent().unwrap()
    );
    let wal = with_suffix(&database, "-wal");
    let shm = with_suffix(&database, "-shm");

    let absent = refusal_state_snapshot(&database, &[&protected_root]);
    std::fs::write(&wal, b"wal-one").unwrap();
    std::fs::write(&shm, b"shm-one").unwrap();
    assert_sqlite_inspection_effects_only(&absent, &database, &[&protected_root]);

    let present = refusal_state_snapshot(&database, &[&protected_root]);
    std::fs::write(&wal, b"wal-two-longer").unwrap();
    std::fs::write(&shm, b"shm-two-longer").unwrap();
    assert_sqlite_inspection_effects_only(&present, &database, &[&protected_root]);

    let before_unrelated = refusal_state_snapshot(&database, &[&protected_root]);
    std::fs::write(protected_root.join("unrelated-wal"), b"other").unwrap();
    let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_sqlite_inspection_effects_only(&before_unrelated, &database, &[&protected_root]);
    }));
    assert!(
        rejected.is_err(),
        "comparator accepted an unrelated WAL-suffixed entry"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn sqlite_inspection_comparator_rejects_every_non_sqlite_or_unsafe_effect() {
    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    fn assert_rejected(case: &str, mutate: impl FnOnce(&std::path::Path)) {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("history.sqlite");
        std::fs::write(&database, b"main").unwrap();
        let before = refusal_state_snapshot(&database, &[directory.path()]);
        mutate(&database);
        let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_sqlite_inspection_effects_only(&before, &database, &[directory.path()]);
        }));
        assert!(rejected.is_err(), "comparator accepted {case}");
    }

    assert_rejected("main-database change", |database| {
        std::fs::write(database, b"changed-main").unwrap();
    });
    assert_rejected("schema-lock creation", |database| {
        std::fs::write(with_suffix(database, ".schema.lock"), b"lock").unwrap();
    });
    assert_rejected("attempt-lock creation", |database| {
        std::fs::create_dir(history_attempt_lock_dir(database)).unwrap();
    });
    assert_rejected("unrelated WAL-suffixed entry", |database| {
        std::fs::write(with_suffix(database, "-unrelated-wal"), b"other").unwrap();
    });
    assert_rejected("unsafe canonical WAL type", |database| {
        std::fs::create_dir(with_suffix(database, "-wal")).unwrap();
    });
    assert_rejected("multi-link canonical SHM", |database| {
        let shm = with_suffix(database, "-shm");
        std::fs::write(&shm, b"shm").unwrap();
        std::fs::hard_link(&shm, with_suffix(database, "-linked-shm")).unwrap();
    });
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn canonical_sidecar_path(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    value.into()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn prepare_owner_gate_live_wal_fixture(
    path: &std::path::Path,
    kind: HistoryAllocationKind,
) -> (
    std::path::PathBuf,
    rusqlite::Connection,
    rusqlite::Connection,
) {
    use std::os::unix::fs::MetadataExt as _;
    match kind {
        HistoryAllocationKind::Configured => {
            drop(SqliteStore::open_shared_history(path).unwrap());
        }
        HistoryAllocationKind::Platform => {
            drop(SqliteStore::open_platform_history(path).unwrap());
        }
    }
    let canonical = canonical_fixture_path(path);
    let writer = rusqlite::Connection::open(&canonical).unwrap();
    let mode: String = writer
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE IF NOT EXISTS owner_gate_wal_fixture(value INTEGER NOT NULL);
                 INSERT INTO owner_gate_wal_fixture VALUES(1);",
        )
        .unwrap();
    let reader = rusqlite::Connection::open(&canonical).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row(
            "SELECT charged_bytes FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    writer
        .execute("INSERT INTO owner_gate_wal_fixture VALUES(2)", [])
        .unwrap();
    for suffix in ["-wal", "-shm"] {
        let sidecar = canonical_sidecar_path(&canonical, suffix);
        let metadata = std::fs::symlink_metadata(&sidecar).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(metadata.nlink(), 1);
    }
    (canonical, reader, writer)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn owner_gate_public_opener(
    route: &str,
    path: &std::path::Path,
) -> Result<SqliteStore, bridge_core::workflow_history::LedgerError> {
    match route {
        "untyped-lifetime" => SqliteStore::open(path),
        "configured-lifetime" => SqliteStore::open_shared_history(path),
        "platform-lifetime" => SqliteStore::open_platform_history(path),
        "concurrent-platform" => SqliteStore::open_history(path),
        "generic-read-only" => SqliteStore::open_history_read_only(path),
        "configured-read-only" => SqliteStore::open_configured_history_read_only(path),
        "platform-read-only" => SqliteStore::open_platform_history_read_only(path),
        "generic-admin" => SqliteStore::open_history_admin(path),
        "configured-admin" => SqliteStore::open_configured_history_admin(path),
        "platform-admin" => SqliteStore::open_platform_history_admin(path),
        other => panic!("unknown owner-gate public route: {other}"),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
struct BoundedCrashFixtureTimeout {
    pid: u32,
    kill: std::io::Result<()>,
    output: std::process::Output,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_bounded_crash_fixture_with_timeout(
    helper: &str,
    path_environment: &str,
    path: &std::path::Path,
    case: &str,
    readiness_path: Option<&std::path::Path>,
    timeout: std::time::Duration,
) -> Option<BoundedCrashFixtureTimeout> {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg(helper)
        .arg("--exact")
        .arg("--nocapture")
        .env(path_environment, path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    if let Some(readiness_path) = readiness_path {
        let expected_pid = pid.to_string();
        let readiness_deadline = std::time::Instant::now() + HISTORY_TEST_HOOK_TIMEOUT;
        let readiness = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Err(format!("exited before readiness: {status}")),
                Ok(None) => {}
                Err(error) => break Err(format!("wait failed: {error}")),
            }
            match std::fs::read_to_string(readiness_path) {
                Ok(observed_pid) if observed_pid == expected_pid => match child.try_wait() {
                    Ok(None) => break Ok(()),
                    Ok(Some(status)) => {
                        break Err(format!("exited while confirming readiness: {status}"));
                    }
                    Err(error) => break Err(format!("confirmation failed: {error}")),
                },
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => break Err(format!("probe failed: {error}")),
            }
            if std::time::Instant::now() >= readiness_deadline {
                break Err("timed out".to_owned());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        if let Err(error) = readiness {
            let kill = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "{case} readiness failed ({error}); kill={kill:?} status={:?}: stdout={} stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output().unwrap();
                assert_eq!(
                    output.status.code(),
                    Some(17),
                    "{case} failed unexpectedly: stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                return None;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                let kill = child.kill();
                let output = child.wait_with_output().unwrap();
                return Some(BoundedCrashFixtureTimeout { pid, kill, output });
            }
            Err(error) => {
                let kill = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!(
                    "{case} wait failed ({error}); kill={kill:?} status={:?}: stdout={} stderr={}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_bounded_crash_fixture(
    helper: &str,
    path_environment: &str,
    path: &std::path::Path,
    case: &str,
) {
    if let Some(BoundedCrashFixtureTimeout {
        pid: _,
        kill,
        output,
    }) = run_bounded_crash_fixture_with_timeout(
        helper,
        path_environment,
        path,
        case,
        None,
        std::time::Duration::from_secs(10),
    ) {
        panic!(
            "{case} timed out; kill={kill:?} status={:?}: stdout={} stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn bounded_crash_fixture_timeout_process_helper() {
    use std::io::Write as _;

    let Some(started_path) = std::env::var_os("A2A_BRIDGE_TEST_BOUNDED_CRASH_FIXTURE_STARTED_PATH")
    else {
        return;
    };
    let mut started = std::fs::File::create(started_path).unwrap();
    write!(started, "{}", std::process::id()).unwrap();
    started.sync_all().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    unsafe { libc::_exit(19) };
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn bounded_crash_fixture_timeout_kills_and_reaps() {
    use std::os::unix::process::ExitStatusExt as _;

    let directory = tempfile::tempdir().unwrap();
    let started_path = directory.path().join("started");
    let outcome = run_bounded_crash_fixture_with_timeout(
        "sqlite::r2f0a_history_tests::bounded_crash_fixture_timeout_process_helper",
        "A2A_BRIDGE_TEST_BOUNDED_CRASH_FIXTURE_STARTED_PATH",
        &started_path,
        "bounded crash fixture timeout oracle",
        Some(&started_path),
        std::time::Duration::from_millis(500),
    )
    .expect("bounded crash fixture returned before its timeout");
    let BoundedCrashFixtureTimeout { pid, kill, output } = outcome;
    assert_eq!(
        std::fs::read_to_string(&started_path).unwrap(),
        pid.to_string(),
        "the timed-out PID was not the helper that proved it started"
    );
    assert!(
        kill.is_ok(),
        "the exact timed-out child was not killed: {kill:?}"
    );
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGKILL),
        "the timed-out child did not terminate from the runner's kill"
    );

    let mut status = 0;
    let wait = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
    assert_eq!(wait, -1, "the timed-out child remained waitable: {wait}");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD),
        "the timed-out child was not reaped"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_owner_gate_safe_sidecars(path: &std::path::Path) {
    use std::os::unix::fs::MetadataExt as _;

    for suffix in ["-wal", "-shm"] {
        let sidecar = canonical_sidecar_path(path, suffix);
        let metadata = std::fs::symlink_metadata(&sidecar).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
        assert_eq!(metadata.nlink(), 1);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_platform_transition_artifacts(
    before: &RefusalStateSnapshot,
    database: &std::path::Path,
    protected_root: &std::path::Path,
) {
    fn transition_owned_path(
        entry: &RefusalEntrySnapshot,
        database: &std::path::Path,
        protected_root: &std::path::Path,
    ) -> bool {
        let mut paths = ["", "-wal", "-shm", "-journal"]
            .into_iter()
            .filter_map(|suffix| {
                canonical_sidecar_path(database, suffix)
                    .strip_prefix(protected_root)
                    .ok()
                    .map(std::path::Path::to_path_buf)
            })
            .collect::<Vec<_>>();
        if let Ok(attempt_locks) = history_attempt_lock_dir(database).strip_prefix(protected_root) {
            paths.push(attempt_locks.to_path_buf());
        }
        paths.iter().any(|path| {
            entry.relative_path == path.as_path() || entry.relative_path.starts_with(path)
        })
    }

    let after = refusal_state_snapshot(database, &[protected_root]);
    let matching_root = std::fs::canonicalize(protected_root).unwrap_or_else(|error| {
        panic!(
            "canonicalize platform-transition protected root {}: {error}",
            protected_root.display()
        )
    });
    assert_eq!(before.directories.len(), 1);
    assert_eq!(after.directories.len(), 1);
    assert_eq!(before.directories[0].root, after.directories[0].root);
    let protected_before = before.directories[0]
        .entries
        .iter()
        .filter(|entry| !transition_owned_path(entry, database, &matching_root))
        .collect::<Vec<_>>();
    let protected_after = after.directories[0]
        .entries
        .iter()
        .filter(|entry| !transition_owned_path(entry, database, &matching_root))
        .collect::<Vec<_>>();
    assert_eq!(
        protected_after, protected_before,
        "platform transition changed unrelated, bridge-lock, or namespace artifacts"
    );

    for ((before_suffix, before_entry), (after_suffix, after_entry)) in before
        .database_artifacts
        .iter()
        .zip(&after.database_artifacts)
    {
        assert_eq!(after_suffix, before_suffix);
        if !matches!(before_suffix.as_str(), "" | "-wal" | "-shm" | "-journal") {
            assert_eq!(
                after_entry, before_entry,
                "platform transition changed bridge artifact {before_suffix}"
            );
        }
    }
    let attempt_locks = after
        .attempt_locks
        .as_ref()
        .expect("platform transition did not establish its attempt-lock namespace");
    assert_eq!(attempt_locks.path.file_type, "directory");
    assert_eq!(attempt_locks.path.mode & 0o777, 0o700);
    assert_eq!(attempt_locks.path.owner, unsafe { libc::geteuid() });
    assert!(attempt_locks.entries.is_empty());
    assert!(
        after.parent_proof_residue.is_empty(),
        "parent-proof residue survived platform transition: {:?}",
        after.parent_proof_residue
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn tagged_platform_wal_crash_process_helper() {
    let Some(path) = std::env::var_os("A2A_BRIDGE_TEST_TAGGED_PLATFORM_WAL_CRASH_PATH") else {
        return;
    };
    let store = SqliteStore::open_platform_history(std::path::Path::new(&path)).unwrap();
    let connection = store.conn.lock().unwrap();
    let mode: String = connection
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    connection
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE owner_gate_crash_marker(value INTEGER NOT NULL);
                 INSERT INTO owner_gate_crash_marker VALUES(1);",
        )
        .unwrap();
    unsafe { libc::_exit(17) };
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_owner_owned_platform_writable_control() {
    use std::os::unix::fs::MetadataExt as _;

    let directory = tempfile::tempdir().unwrap();
    let alias_child = directory.path().join("lexical-alias");
    std::fs::create_dir(&alias_child).unwrap();
    let protected_root = alias_child.join("..");
    let path = protected_root.join("platform-writable.sqlite");
    run_bounded_crash_fixture(
        "sqlite::r2f0a_history_tests::tagged_platform_wal_crash_process_helper",
        "A2A_BRIDGE_TEST_TAGGED_PLATFORM_WAL_CRASH_PATH",
        &path,
        "tagged platform WAL crash fixture",
    );
    let canonical = canonical_fixture_path(&path);
    assert_ne!(
        canonical.parent().unwrap(),
        protected_root,
        "the fixture requires a caller-spelled root that does not prefix the canonical database"
    );
    assert_eq!(
        std::fs::canonicalize(&protected_root).unwrap(),
        canonical.parent().unwrap(),
        "the lexical alias must resolve to the canonical database parent"
    );
    assert_owner_gate_safe_sidecars(&canonical);
    assert!(
        std::fs::metadata(canonical_sidecar_path(&canonical, "-wal"))
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false),
        "tagged platform crash fixture did not retain committed WAL state"
    );
    let stale_directory = tempfile::tempdir().unwrap();
    let stale_main = stale_directory.path().join("stale-main.sqlite");
    std::fs::copy(&canonical, &stale_main).unwrap();
    let stale_marker = rusqlite::Connection::open(&stale_main)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM owner_gate_crash_marker", [], |row| {
            row.get::<_, i64>(0)
        })
        .ok();
    assert_ne!(
        stale_marker,
        Some(1),
        "the control requires its committed marker to remain in crash-residue WAL"
    );

    let unrelated = protected_root.join("owner-control-unrelated");
    std::fs::write(&unrelated, b"unrelated-owner-control").unwrap();
    let namespace = std::fs::symlink_metadata(&protected_root).unwrap();
    let namespace_identity = (
        namespace.dev(),
        namespace.ino(),
        namespace.mode(),
        namespace.uid(),
        namespace.gid(),
    );
    assert_owner_gate_safe_sidecars(&canonical);
    let before = refusal_state_snapshot(&canonical, &[&protected_root]);
    let (_control, reached, proceed) = arm_platform_open_after_initial_probe(&canonical);
    let opener_path = canonical.clone();
    let opener = std::thread::spawn(move || SqliteStore::open_history(&opener_path));
    reached
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("owner-owned platform opener did not inspect crash-residue WAL");
    assert_sqlite_inspection_effects_only(&before, &canonical, &[&protected_root]);
    proceed.send(()).unwrap();
    let store = opener
        .join()
        .unwrap()
        .expect("owner-owned platform writable crash-residue fixture was rejected");

    {
        let connection = store.conn.lock().unwrap();
        let marker: i64 = connection
            .query_row("SELECT COUNT(*) FROM owner_gate_crash_marker", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(marker, 1, "platform transition lost the WAL-only marker");
        let allocation: (i64, String, String, i64, i64, i64) = connection
            .query_row(
                "SELECT COUNT(*), allocation_kind, allocation_state,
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
                    ))
                },
            )
            .unwrap();
        assert_eq!(allocation, (1, "platform".into(), "ready".into(), 0, 0, 0));
        let journal_mode: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert!(matches!(
            journal_mode.as_str(),
            "delete" | "truncate" | "persist"
        ));
    }
    drop(store);
    drop(SqliteStore::open_platform_history_read_only(&canonical).unwrap());

    for suffix in ["-wal", "-shm"] {
        let sidecar = canonical_sidecar_path(&canonical, suffix);
        if sidecar.exists() {
            let metadata = std::fs::symlink_metadata(&sidecar).unwrap();
            assert!(metadata.file_type().is_file());
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
            assert_eq!(metadata.nlink(), 1);
        }
    }
    assert_eq!(
        std::fs::read(&unrelated).unwrap(),
        b"unrelated-owner-control"
    );
    let namespace = std::fs::symlink_metadata(&protected_root).unwrap();
    assert_eq!(
        (
            namespace.dev(),
            namespace.ino(),
            namespace.mode(),
            namespace.uid(),
            namespace.gid(),
        ),
        namespace_identity,
        "platform transition changed the protected namespace identity"
    );
    assert_platform_transition_artifacts(&before, &canonical, &protected_root);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_owner_owned_sidecar_controls() {
    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (case, kind, route) in [
        (
            "configured-read-only",
            HistoryAllocationKind::Configured,
            "configured-read-only",
        ),
        (
            "platform-read-only",
            HistoryAllocationKind::Platform,
            "platform-read-only",
        ),
        (
            "configured-writable",
            HistoryAllocationKind::Configured,
            "configured-lifetime",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{case}.sqlite"));
        let (canonical, _reader, _writer) = prepare_owner_gate_live_wal_fixture(&path, kind);
        assert_owner_gate_safe_sidecars(&canonical);
        let before = refusal_state_snapshot(&canonical, &[directory.path()]);
        drop(
            owner_gate_public_opener(route, &canonical).unwrap_or_else(|error| {
                panic!("owner-owned {case} route {route} was rejected: {error:?}")
            }),
        );
        assert_sqlite_inspection_effects_only(&before, &canonical, &[directory.path()]);
    }
    run_owner_owned_platform_writable_control();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn canonical_sidecar_owner_process_helper() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::MetadataExt as _;

    let Some(path) = std::env::var_os("A2A_BRIDGE_TEST_OWNER_GATE_PATH") else {
        return;
    };
    let path = std::path::PathBuf::from(path);
    assert_eq!(unsafe { libc::geteuid() }, 65_534);
    assert_eq!(unsafe { libc::getegid() }, 65_534);
    let foreign_suffix =
        std::env::var("A2A_BRIDGE_TEST_OWNER_GATE_SUFFIX").expect("foreign suffix");
    let foreign = canonical_sidecar_path(&path, &foreign_suffix);
    let metadata = std::fs::symlink_metadata(&foreign).unwrap();
    assert!(metadata.file_type().is_file());
    assert_eq!(metadata.nlink(), 1);
    assert_ne!(metadata.uid(), unsafe { libc::geteuid() });

    let routes = std::env::var("A2A_BRIDGE_TEST_OWNER_GATE_ROUTES").expect("public routes");
    for route in routes.split(',') {
        let parent = path.parent().unwrap();
        let parent_before = refusal_entry_snapshot(parent, parent).unwrap();
        let before = refusal_state_snapshot(&path, &[parent]);
        let error = match owner_gate_public_opener(route, &path) {
            Ok(store) => {
                drop(store);
                panic!("foreign-owned canonical {foreign_suffix} was accepted by {route}");
            }
            Err(error) => error,
        };
        assert_plain_error(error, R::Open);
        assert_refusal_state_unchanged(&before, &path, &[parent]);
        assert_eq!(
            refusal_entry_snapshot(parent, parent).unwrap(),
            parent_before
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn foreign_owned_canonical_wal_and_shm_are_refused_before_sqlite_inspection() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::os::unix::process::CommandExt as _;

    fn chown(path: &std::path::Path, uid: u32, gid: u32) {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(path.as_ptr(), uid, gid) }, 0);
    }

    fn chown_tree(path: &std::path::Path, uid: u32, gid: u32) {
        if path.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                chown_tree(&entry.unwrap().path(), uid, gid);
            }
        }
        chown(path, uid, gid);
    }

    fn run_child(path: &std::path::Path, suffix: &str, routes: &[&str], case: &str) {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("sqlite::r2f0a_history_tests::canonical_sidecar_owner_process_helper")
            .arg("--exact")
            .arg("--nocapture")
            .env("A2A_BRIDGE_TEST_OWNER_GATE_PATH", path)
            .env("A2A_BRIDGE_TEST_OWNER_GATE_SUFFIX", suffix)
            .env("A2A_BRIDGE_TEST_OWNER_GATE_ROUTES", routes.join(","))
            .uid(65_534)
            .gid(65_534)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                let output = child.wait_with_output().unwrap();
                panic!(
                    "{case} timed out: stdout={} stderr={}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{case} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    if unsafe { libc::geteuid() } != 0 {
        eprintln!("skipping only the foreign-UID arm: constructing it requires effective root");
        run_owner_owned_sidecar_controls();
        return;
    }

    let configured_routes = [
        "configured-read-only",
        "generic-read-only",
        "untyped-lifetime",
        "configured-lifetime",
        "generic-admin",
        "configured-admin",
    ];
    let platform_routes = [
        "platform-read-only",
        "platform-lifetime",
        "concurrent-platform",
        "platform-admin",
    ];
    for suffix in ["-wal", "-shm"] {
        for (kind, routes) in [
            (
                HistoryAllocationKind::Configured,
                configured_routes.as_slice(),
            ),
            (HistoryAllocationKind::Platform, platform_routes.as_slice()),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(format!(
                "{}{}.sqlite",
                kind.as_str(),
                suffix.trim_start_matches('-')
            ));
            let (canonical, _reader, _writer) = prepare_owner_gate_live_wal_fixture(&path, kind);
            chown_tree(directory.path(), 65_534, 65_534);
            let foreign = canonical_sidecar_path(&canonical, suffix);
            chown(&foreign, 0, 0);
            std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o666)).unwrap();

            let foreign_metadata = std::fs::symlink_metadata(&foreign).unwrap();
            assert!(foreign_metadata.file_type().is_file());
            assert_eq!(foreign_metadata.nlink(), 1);
            assert_ne!(foreign_metadata.uid(), 65_534);
            let other_suffix = if suffix == "-wal" { "-shm" } else { "-wal" };
            let other_metadata =
                std::fs::symlink_metadata(canonical_sidecar_path(&canonical, other_suffix))
                    .unwrap();
            assert!(other_metadata.file_type().is_file());
            assert_eq!(other_metadata.nlink(), 1);
            assert_eq!(other_metadata.uid(), 65_534);
            assert_eq!(std::fs::metadata(directory.path()).unwrap().uid(), 65_534);
            assert_eq!(std::fs::metadata(&canonical).unwrap().uid(), 65_534);
            let fixture_snapshot = refusal_directory_snapshot(directory.path());
            let foreign_relative = foreign.strip_prefix(directory.path()).unwrap();
            for entry in &fixture_snapshot.entries {
                if entry.relative_path == foreign_relative {
                    assert_ne!(entry.owner, 65_534);
                } else {
                    assert_eq!(entry.owner, 65_534);
                }
            }

            run_child(
                &canonical,
                suffix,
                routes,
                &format!("{} {suffix}", kind.as_str()),
            );
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn owner_owned_canonical_wal_and_shm_remain_accepted() {
    run_owner_owned_sidecar_controls();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn selected_platform_fresh_root_bootstraps_exact_modes_and_durable_history() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let directory = tempfile::tempdir().unwrap();
    let anchor = directory.path().join("owned-anchor");
    std::fs::create_dir(&anchor).unwrap();
    std::fs::set_permissions(&anchor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let state_parent = anchor.join("state");
    let state_root = state_parent.join("a2a-bridge");
    let selection = selected_history(state_root.join("workflow-history.sqlite"));

    let store = selection.open_concurrent().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    drop(store);

    for created in [&state_parent, &state_root] {
        let metadata = std::fs::metadata(created).unwrap();
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    }
    let reopened = selection.open_concurrent().unwrap();
    assert!(reopened
        .attempt(&row.identity.attempt_id)
        .await
        .unwrap()
        .unwrap()
        .terminal
        .is_some());
    drop(reopened);
    drop(
        selection
            .open_lifetime()
            .expect("the selected lifetime writer reuses the same bootstrap"),
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selection_and_path_taking_openers_do_not_bootstrap() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let state_root = directory.path().join("pure").join("a2a-bridge");
    let selection = selected_history(state_root.join("workflow-history.sqlite"));
    assert_eq!(selection.path(), state_root.join("workflow-history.sqlite"));
    assert!(
        !state_root.exists(),
        "pure path inspection created the root"
    );

    let configured_parent = directory.path().join("configured-missing");
    let configured_path = configured_parent.join("history.sqlite");
    for error in [
        SqliteStore::open(&configured_path).err().unwrap(),
        SqliteStore::open_shared_history(&configured_path)
            .err()
            .unwrap(),
        SqliteStore::open_platform_history(&configured_path)
            .err()
            .unwrap(),
        SqliteStore::open_history(&configured_path).err().unwrap(),
        SqliteStore::open_history_admin(&configured_path)
            .err()
            .unwrap(),
    ] {
        assert_plain_error(error, R::ReadOnlyParent);
    }
    assert!(
        !configured_parent.exists(),
        "a caller-path opener bootstrapped its missing parent"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_platform_preserves_existing_permissive_directory_mode() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().unwrap();
    let state_root = directory.path().join("existing-state");
    std::fs::create_dir(&state_root).unwrap();
    std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o777)).unwrap();
    let selection = selected_history(state_root.join("workflow-history.sqlite"));
    drop(selection.open_concurrent().unwrap());
    assert_eq!(
        std::fs::metadata(&state_root).unwrap().permissions().mode() & 0o777,
        0o777,
        "bootstrap must not chmod an accepted existing directory"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_platform_rejects_final_symlink_and_wrong_type_without_artifacts() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let victim = directory.path().join("victim");
    std::fs::create_dir(&victim).unwrap();
    std::fs::write(victim.join("sentinel"), b"victim-bytes").unwrap();

    let final_alias = directory.path().join("state-alias");
    symlink(&victim, &final_alias).unwrap();
    let error = selected_history(final_alias.join("workflow-history.sqlite"))
        .open_concurrent()
        .err()
        .unwrap();
    assert_plain_error(error, R::Open);
    assert_eq!(
        std::fs::read(victim.join("sentinel")).unwrap(),
        b"victim-bytes"
    );

    let regular = directory.path().join("state-file");
    std::fs::write(&regular, b"regular-bytes").unwrap();
    let error = selected_history(regular.join("workflow-history.sqlite"))
        .open_lifetime()
        .err()
        .unwrap();
    assert_plain_error(error, R::Open);
    assert_eq!(std::fs::read(&regular).unwrap(), b"regular-bytes");

    let intermediate = directory.path().join("intermediate-file");
    std::fs::write(&intermediate, b"intermediate-bytes").unwrap();
    let error = selected_history(intermediate.join("state").join("workflow-history.sqlite"))
        .open_concurrent()
        .err()
        .unwrap();
    assert_plain_error(error, R::Open);
    assert_eq!(std::fs::read(&intermediate).unwrap(), b"intermediate-bytes");
    assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 1);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn post_mkdir_swap_refuses_without_mutating_victim_or_creating_store_artifacts() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::PermissionsExt as _;

    let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let anchor = directory.path().join("anchor");
    std::fs::create_dir(&anchor).unwrap();
    let state_root = anchor.join("state");
    let selection = selected_history(state_root.join("workflow-history.sqlite"));
    let (_hook, reached, proceed) =
        arm_platform_pause(&state_root, PlatformBootstrapPausePoint::AfterMkdir(0));

    let opener = std::thread::spawn(move || selection.open_concurrent());
    reached
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("opener did not reach the post-mkdir barrier");
    let filtered = anchor.join("filtered-entry");
    std::fs::rename(&state_root, &filtered).unwrap();
    std::fs::create_dir(&state_root).unwrap();
    std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::write(state_root.join("sentinel"), b"victim-bytes").unwrap();
    proceed.send(()).unwrap();

    let error = opener
        .join()
        .unwrap()
        .err()
        .expect("victim swap must refuse");
    assert_plain_error(error, R::Open);
    assert_eq!(
        std::fs::metadata(&state_root).unwrap().permissions().mode() & 0o777,
        0o777
    );
    assert_eq!(
        std::fs::read(state_root.join("sentinel")).unwrap(),
        b"victim-bytes"
    );
    assert!(std::fs::read_dir(filtered).unwrap().next().is_none());
    assert_no_history_artifacts(directory.path());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_selected_post_bootstrap_topology_loss(open_lifetime: bool) {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let anchor = directory.path().join("anchor");
    std::fs::create_dir(&anchor).unwrap();
    let state_root = anchor.join("state");
    let selection = selected_history(state_root.join("workflow-history.sqlite"));
    let (_hook, reached, proceed) = arm_platform_pause(
        &canonical_late_hook_path(&anchor, &state_root),
        PlatformBootstrapPausePoint::AfterBootstrap,
    );

    let opener = std::thread::spawn(move || {
        if open_lifetime {
            selection.open_lifetime()
        } else {
            selection.open_concurrent()
        }
    });
    reached
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("opener did not pause after selected bootstrap");
    let held = anchor.join("held-state");
    std::fs::rename(&state_root, &held).unwrap();
    proceed.send(()).unwrap();

    let error = opener
        .join()
        .unwrap()
        .err()
        .expect("post-bootstrap topology loss must refuse");
    assert_plain_error(error, R::Open);
    assert!(!state_root.exists());
    let metadata = std::fs::metadata(&held).unwrap();
    assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    assert!(std::fs::read_dir(&held).unwrap().next().is_none());
    assert_no_history_artifacts(directory.path());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_concurrent_topology_loss_after_bootstrap_maps_to_open() {
    assert_selected_post_bootstrap_topology_loss(false);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_lifetime_topology_loss_after_bootstrap_maps_to_open() {
    assert_selected_post_bootstrap_topology_loss(true);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn intermediate_same_object_alias_refuses_before_handoff_or_store_effects() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::symlink;

    let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let anchor = directory.path().join("anchor");
    std::fs::create_dir(&anchor).unwrap();
    let state_root = anchor.join("a").join("b");
    let selection = selected_history(state_root.join("workflow-history.sqlite"));
    let (_hook, reached, proceed) = arm_platform_pause(
        &canonical_late_hook_path(&anchor, &state_root),
        PlatformBootstrapPausePoint::BeforeHandoff,
    );

    let opener = std::thread::spawn(move || selection.open_concurrent());
    reached
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("opener did not reach the handoff barrier");
    let held = anchor.join("held");
    std::fs::rename(anchor.join("a"), &held).unwrap();
    std::fs::write(held.join("b/sentinel"), b"alias-bytes").unwrap();
    symlink("held", anchor.join("a")).unwrap();
    proceed.send(()).unwrap();

    let error = opener
        .join()
        .unwrap()
        .err()
        .expect("intermediate alias must refuse");
    assert_plain_error(error, R::Open);
    assert_eq!(
        std::fs::read(held.join("b/sentinel")).unwrap(),
        b"alias-bytes"
    );
    assert_no_history_artifacts(directory.path());
}

#[cfg(target_os = "linux")]
#[test]
fn removed_retained_anchor_maps_mkdirat_enoent_to_open() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let anchor = directory.path().join("anchor");
    std::fs::create_dir(&anchor).unwrap();
    let state_root = anchor.join("state");
    let selection = selected_history(state_root.join("workflow-history.sqlite"));
    let (_hook, reached, proceed) =
        arm_platform_pause(&state_root, PlatformBootstrapPausePoint::BeforeMkdir(0));

    let opener = std::thread::spawn(move || selection.open_concurrent());
    reached
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("opener did not retain the anchor before mkdirat");
    std::fs::remove_dir(&anchor).unwrap();
    proceed.send(()).unwrap();

    let error = opener
        .join()
        .unwrap()
        .err()
        .expect("removed anchor must refuse");
    assert_plain_error(error, R::Open);
    assert!(std::fs::read_dir(directory.path())
        .unwrap()
        .next()
        .is_none());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn forced_benign_eexist_records_one_creator_and_one_existing_open() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    fn assert_no_parent_proof_residue(directory: &std::path::Path) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
            assert!(!entry
                .file_name()
                .to_string_lossy()
                .starts_with(HISTORY_PARENT_PROOF_PREFIX));
            if metadata.is_dir() {
                assert_no_parent_proof_residue(&entry.path());
            }
        }
    }

    let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let anchor = directory.path().join("anchor");
    std::fs::create_dir(&anchor).unwrap();
    let state_root = anchor.join("state");
    let selection_a = selected_history(state_root.join("workflow-history.sqlite"));
    let selection_b = selected_history(state_root.join("workflow-history.sqlite"));
    PLATFORM_BOOTSTRAP_MKDIR_OUTCOMES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .remove(&state_root);
    let (_hook, reached, proceed) =
        arm_platform_pause(&state_root, PlatformBootstrapPausePoint::BeforeMkdir(0));

    let opener_a = std::thread::spawn(move || selection_a.open_concurrent());
    reached
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("opener A did not classify the root missing");
    drop(
        selection_b
            .open_concurrent()
            .expect("opener B creates the suffix"),
    );
    proceed.send(()).unwrap();
    drop(
        opener_a
            .join()
            .unwrap()
            .expect("opener A accepts benign EEXIST"),
    );

    let outcomes = PLATFORM_BOOTSTRAP_MKDIR_OUTCOMES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .get(&state_root)
        .copied()
        .unwrap_or_default();
    assert_eq!(outcomes, (1, 1));
    let database = state_root.join("workflow-history.sqlite");
    assert!(database.is_file());
    let attempt_locks = history_attempt_lock_dir(&database);
    let metadata = std::fs::metadata(&attempt_locks).unwrap();
    assert!(metadata.is_dir());
    assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    assert!(std::fs::read_dir(&attempt_locks).unwrap().next().is_none());
    assert_no_parent_proof_residue(directory.path());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn synchronized_selected_platform_creators_converge() {
    let directory = tempfile::tempdir().unwrap();
    let anchor = directory.path().join("owned");
    std::fs::create_dir(&anchor).unwrap();
    let selection = std::sync::Arc::new(selected_history(
        anchor
            .join("missing")
            .join("a2a-bridge")
            .join("workflow-history.sqlite"),
    ));
    let canonical_database = canonical_late_hook_path(&anchor, selection.path());
    let mut lock_path = canonical_database.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock_path = std::path::PathBuf::from(lock_path);
    let (_control, (mut reached, proceed)) = arm_history_file_open_control(
        &lock_path,
        &[],
        &[
            HistoryFileOpenPausePoint::AfterInitialExistingNotFound,
            HistoryFileOpenPausePoint::AfterInitialExistingNotFound,
        ],
    );
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut joins = Vec::new();
    for _ in 0..2 {
        let selection = selection.clone();
        let barrier = barrier.clone();
        joins.push(std::thread::spawn(move || {
            barrier.wait();
            selection.open_concurrent()
        }));
    }
    for pause in reached.drain(..) {
        pause
            .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
            .expect("both creators must pass actual initial Existing/ENOENT");
    }
    for release in &proceed {
        release.send(()).unwrap();
    }
    let stores = joins
        .into_iter()
        .map(|join| join.join().unwrap().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(stores.len(), 2);
    for store in &stores {
        assert_eq!(
            store.history_path.as_deref(),
            Some(canonical_database.as_path())
        );
    }
    let (observations, actual_syscalls) = history_file_open_observations(&lock_path);
    assert_eq!(actual_syscalls, 5);
    assert_eq!(
        observations
            .iter()
            .filter(|observation| {
                observation.state == HistoryFileOpenState::ExclusiveCreate
                    && observation.outcome == HistoryFileOpenObservedOutcome::Opened
            })
            .count(),
        1
    );
    assert_eq!(
        observations
            .iter()
            .filter(|observation| {
                observation.state == HistoryFileOpenState::ExclusiveCreate
                    && observation.outcome == HistoryFileOpenObservedOutcome::Errno(libc::EEXIST)
            })
            .count(),
        1
    );
    assert_eq!(
        observations
            .iter()
            .filter(|observation| {
                observation.state == HistoryFileOpenState::Existing
                    && observation.outcome == HistoryFileOpenObservedOutcome::Opened
            })
            .count(),
        1
    );
    drop(stores);
    assert!(selection.path().exists());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_platform_creators_wait_and_reprobe_untagged_and_migrating_winners() {
    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for point in [
        PlatformOpenPausePoint::WhileUntaggedUnderSchemaLock,
        PlatformOpenPausePoint::AfterMigratingBeforeReady,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workflow-history.sqlite");
        drop(SqliteStore::open(&path).unwrap());
        let canonical = canonical_fixture_path(&path);
        let (control, reached, proceed, blocked) = arm_platform_open_control(&canonical, point);
        let winner_selection = selected_history(path.clone());
        let winner = std::thread::spawn(move || winner_selection.open_concurrent());
        reached
            .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
            .expect("winner did not pause under the schema lock");

        let loser_selection = selected_history(path.clone());
        let loser = std::thread::spawn(move || loser_selection.open_concurrent());
        blocked
            .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
            .expect("loser did not observe the real WouldBlock");
        proceed.send(()).unwrap();

        let winner_store = winner
            .join()
            .unwrap()
            .expect("winner must finish the platform migration");
        let loser_store = loser
            .join()
            .unwrap()
            .expect("loser must wait, reprobe, and converge");
        assert_eq!(
            winner_store.history_path.as_deref(),
            Some(canonical.as_path())
        );
        assert_eq!(
            loser_store.history_path.as_deref(),
            Some(canonical.as_path())
        );
        drop(winner_store);
        drop(loser_store);
        assert_eq!(
            probe_history_allocation_kind(&canonical).unwrap(),
            Some(HistoryAllocationKind::Platform)
        );
        let state: String = rusqlite::Connection::open(&canonical)
            .unwrap()
            .query_row(
                "SELECT allocation_state FROM workflow_history_allocation WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "ready");
        drop(control);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_platform_hostile_eexist_identity_race_and_unexpected_io_are_typed() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    fn arm(failpoint: PlatformBootstrapFailpoint) {
        PLATFORM_BOOTSTRAP_FAILPOINT.with(|slot| slot.set(Some(failpoint)));
    }

    fn fixture() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        PlatformHistorySelection,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let anchor = directory.path().join("owned-anchor");
        std::fs::create_dir(&anchor).unwrap();
        let selection = selected_history(
            anchor
                .join("first")
                .join("second")
                .join("workflow-history.sqlite"),
        );
        (directory, anchor, selection)
    }

    let (_directory, anchor, selection) = fixture();
    arm(PlatformBootstrapFailpoint::HostileEexist);
    assert_plain_error(selection.open_concurrent().err().unwrap(), R::Open);
    assert_eq!(
        std::fs::read_link(anchor.join("first")).unwrap(),
        std::path::PathBuf::from(".")
    );
    assert!(!selection.path().exists());

    let (_directory, anchor, selection) = fixture();
    arm(PlatformBootstrapFailpoint::IdentityMismatch);
    assert_plain_error(selection.open_lifetime().err().unwrap(), R::Open);
    assert!(anchor.join("first").is_dir());
    assert!(anchor.join(".a2a-bridge-bootstrap-raced-away").is_dir());
    assert!(!selection.path().exists());

    let (_directory, anchor, selection) = fixture();
    arm(PlatformBootstrapFailpoint::UnexpectedIo);
    assert_plain_error(selection.open_concurrent().err().unwrap(), R::Io);
    assert!(
        std::fs::read_dir(&anchor).unwrap().next().is_none(),
        "unexpected I/O must precede the namespace mutation"
    );
    assert!(!selection.path().exists());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn platform_selection_environment_process_helper() {
    let Some(case) = std::env::var_os("A2A_BRIDGE_TEST_PLATFORM_SELECTION_CASE") else {
        return;
    };
    let anchor = std::path::PathBuf::from(
        std::env::var_os("A2A_BRIDGE_TEST_PLATFORM_SELECTION_ANCHOR").unwrap(),
    );
    std::env::remove_var("A2A_BRIDGE_STATE_DIR");
    std::env::remove_var("XDG_STATE_HOME");
    std::env::remove_var("HOME");

    match case.to_str().unwrap() {
        "relative-override" => {
            std::env::set_var("A2A_BRIDGE_STATE_DIR", "relative-state");
            std::env::set_var("HOME", anchor.join("unused-home"));
            match select_platform_history() {
                Err(error) => assert_plain_error(
                    error,
                    bridge_core::workflow_history::LedgerUnavailableReason::Open,
                ),
                Ok(selection) => {
                    let selected = selection.path().to_path_buf();
                    drop(selection.open_concurrent());
                    panic!(
                        "relative explicit state root selected and opened as {}",
                        selected.display()
                    );
                }
            }
        }
        "relative-home" => {
            std::env::set_var("HOME", "relative-home");
            match select_platform_history() {
                Err(error) => assert_plain_error(
                    error,
                    bridge_core::workflow_history::LedgerUnavailableReason::Open,
                ),
                Ok(selection) => {
                    let selected = selection.path().to_path_buf();
                    drop(selection.open_concurrent());
                    panic!(
                        "relative HOME selected and opened as {}",
                        selected.display()
                    );
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        "relative-xdg-absolute-home" => {
            let home = anchor.join("absolute-home");
            std::fs::create_dir_all(&home).unwrap();
            std::env::set_var("XDG_STATE_HOME", "relative-xdg");
            std::env::set_var("HOME", &home);
            let selection = select_platform_history().unwrap();
            let selected = selection.path().to_path_buf();
            drop(selection.open_concurrent().unwrap());
            assert_eq!(
                selected,
                home.join(".local/state/a2a-bridge/workflow-history.sqlite")
            );
        }
        #[cfg(not(target_os = "macos"))]
        "relative-xdg-missing-home" | "relative-xdg-empty-home" | "relative-xdg-relative-home" => {
            std::env::set_var("XDG_STATE_HOME", "relative-xdg");
            if case == "relative-xdg-empty-home" {
                std::env::set_var("HOME", "");
            } else if case == "relative-xdg-relative-home" {
                std::env::set_var("HOME", "relative-home");
            }
            match select_platform_history() {
                Err(error) => assert_plain_error(
                    error,
                    bridge_core::workflow_history::LedgerUnavailableReason::Open,
                ),
                Ok(selection) => {
                    let selected = selection.path().to_path_buf();
                    drop(selection.open_concurrent());
                    panic!("relative XDG selected and opened as {}", selected.display());
                }
            }
        }
        "xdg-without-home" => {
            let xdg = anchor.join("xdg");
            std::env::set_var("XDG_STATE_HOME", &xdg);
            let selection = select_platform_history().unwrap();
            assert_eq!(
                selection.path(),
                xdg.join("a2a-bridge/workflow-history.sqlite")
            );
            drop(selection.open_concurrent().unwrap());
        }
        "empty-xdg-falls-back" => {
            let home = anchor.join("home");
            std::fs::create_dir(&home).unwrap();
            std::env::set_var("XDG_STATE_HOME", "");
            std::env::set_var("HOME", &home);
            let selection = select_platform_history().unwrap();
            assert_eq!(
                selection.path(),
                home.join(".local/state/a2a-bridge/workflow-history.sqlite")
            );
            drop(selection.open_concurrent().unwrap());
        }
        "missing-home" => {
            assert_plain_error(
                select_platform_history().err().unwrap(),
                bridge_core::workflow_history::LedgerUnavailableReason::Open,
            );
            assert!(std::fs::read_dir(&anchor).unwrap().next().is_none());
        }
        "empty-home" => {
            std::env::set_var("HOME", "");
            assert_plain_error(
                select_platform_history().err().unwrap(),
                bridge_core::workflow_history::LedgerUnavailableReason::Open,
            );
            assert!(std::fs::read_dir(&anchor).unwrap().next().is_none());
        }
        "default-home" => {
            let home = anchor.join("home");
            std::fs::create_dir(&home).unwrap();
            std::env::set_var("HOME", &home);
            let selection = select_platform_history().unwrap();
            #[cfg(target_os = "macos")]
            assert_eq!(
                selection.path(),
                home.join("Library/Application Support/a2a-bridge/workflow-history.sqlite")
            );
            #[cfg(not(target_os = "macos"))]
            assert_eq!(
                selection.path(),
                home.join(".local/state/a2a-bridge/workflow-history.sqlite")
            );
            drop(selection.open_concurrent().unwrap());
            assert!(selection.path().is_file());
        }
        "empty-override" => {
            std::env::set_var("A2A_BRIDGE_STATE_DIR", "");
            std::env::set_var("HOME", anchor.join("unused-home"));
            assert_plain_error(
                select_platform_history().err().unwrap(),
                bridge_core::workflow_history::LedgerUnavailableReason::Open,
            );
            assert!(std::fs::read_dir(&anchor).unwrap().next().is_none());
        }
        "explicit-no-fallback" => {
            let explicit = anchor.join("explicit").join("deep");
            std::env::set_var("A2A_BRIDGE_STATE_DIR", &explicit);
            std::env::set_var("HOME", anchor.join("unused-home"));
            let selection = select_platform_history().unwrap();
            assert_eq!(selection.path(), explicit.join("workflow-history.sqlite"));
            drop(selection.open_concurrent().unwrap());
            assert!(selection.path().exists());
            assert!(!anchor.join("unused-home").exists());
        }
        "selection-only" => {
            let pure = anchor.join("pure");
            std::env::set_var("A2A_BRIDGE_STATE_DIR", &pure);
            assert_eq!(
                platform_history_path().unwrap(),
                pure.join("workflow-history.sqlite")
            );
            assert!(!pure.exists());
        }
        other => panic!("unknown platform selection case {other}"),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn platform_selection_rejects_relative_roots_without_cwd_effects() {
    #[cfg(target_os = "macos")]
    let cases = vec!["relative-override", "relative-home"];
    #[cfg(not(target_os = "macos"))]
    let cases = vec![
        "relative-override",
        "relative-home",
        "relative-xdg-absolute-home",
        "relative-xdg-missing-home",
        "relative-xdg-empty-home",
        "relative-xdg-relative-home",
    ];

    for case in cases {
        let directory = tempfile::tempdir().unwrap();
        for cwd_name in ["cwd-one", "cwd-two"] {
            let cwd = directory.path().join(cwd_name);
            std::fs::create_dir(&cwd).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("sqlite::r2f0a_history_tests::platform_selection_environment_process_helper")
                .arg("--exact")
                .arg("--nocapture")
                .current_dir(&cwd)
                .env_remove("A2A_BRIDGE_STATE_DIR")
                .env_remove("XDG_STATE_HOME")
                .env_remove("HOME")
                .env("A2A_BRIDGE_TEST_PLATFORM_SELECTION_CASE", case)
                .env(
                    "A2A_BRIDGE_TEST_PLATFORM_SELECTION_ANCHOR",
                    directory.path(),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "stable-root subprocess {case} in {cwd_name} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            for relative in ["relative-state", "relative-home", "relative-xdg"] {
                assert!(
                    !cwd.join(relative).exists(),
                    "{case} created cwd-relative state below {cwd_name}/{relative}"
                );
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn platform_selection_environment_is_subprocess_isolated_and_pure() {
    #[cfg(target_os = "macos")]
    let cases = vec![
        "missing-home",
        "empty-home",
        "default-home",
        "empty-override",
        "explicit-no-fallback",
        "selection-only",
    ];
    #[cfg(not(target_os = "macos"))]
    let cases = vec![
        "missing-home",
        "empty-home",
        "default-home",
        "empty-override",
        "explicit-no-fallback",
        "selection-only",
        "xdg-without-home",
        "empty-xdg-falls-back",
    ];

    for case in cases {
        let directory = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("sqlite::r2f0a_history_tests::platform_selection_environment_process_helper")
            .arg("--exact")
            .arg("--nocapture")
            .env_remove("A2A_BRIDGE_STATE_DIR")
            .env_remove("XDG_STATE_HOME")
            .env_remove("HOME")
            .env("A2A_BRIDGE_TEST_PLATFORM_SELECTION_CASE", case)
            .env(
                "A2A_BRIDGE_TEST_PLATFORM_SELECTION_ANCHOR",
                directory.path(),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "platform selection subprocess {case} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_platform_privilege_process_helper() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let Some(case) = std::env::var_os("A2A_BRIDGE_TEST_PLATFORM_PRIVILEGE_CASE") else {
        return;
    };
    let anchor = std::path::PathBuf::from(
        std::env::var_os("A2A_BRIDGE_TEST_PLATFORM_PRIVILEGE_ANCHOR").unwrap(),
    );
    let selection = selected_history(
        anchor
            .join("first")
            .join("second")
            .join("workflow-history.sqlite"),
    );
    if case == "preserving-umask" {
        drop(selection.open_concurrent().unwrap());
        for created in [anchor.join("first"), anchor.join("first/second")] {
            let metadata = std::fs::metadata(created).unwrap();
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        }
        assert!(selection.path().is_file());
        return;
    }
    if case == "owner-masking-swap" {
        let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
        let state_root = anchor.join("first").join("second");
        let replacement = anchor.join("replacement");
        std::fs::create_dir(&replacement).unwrap();
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sentinel = replacement.join("sentinel");
        std::fs::write(&sentinel, b"replacement-bytes").unwrap();
        std::fs::set_permissions(&sentinel, std::fs::Permissions::from_mode(0o400)).unwrap();
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o500)).unwrap();
        let database = selection.path().to_path_buf();
        let (_hook, reached, proceed) =
            arm_platform_pause(&state_root, PlatformBootstrapPausePoint::AfterMkdir(0));
        let opener = std::thread::spawn(move || selection.open_concurrent());
        reached
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("opener did not reach the owner-masking swap barrier");
        let filtered = anchor.join("filtered-entry");
        let first = anchor.join("first");
        // Some macOS CI filesystems refuse to rename a non-writable directory even
        // within one parent. Make only the hidden raced-away inode writable for the
        // fixture operation, then restore the owner-masked state before production
        // observes the replacement or the assertions inspect the residue.
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(&first, &filtered).unwrap();
        std::fs::set_permissions(&filtered, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o700)).unwrap();
        let installed = anchor.join("first");
        std::fs::rename(&replacement, &installed).unwrap();
        std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o500)).unwrap();
        proceed.send(()).unwrap();

        let error = opener
            .join()
            .unwrap()
            .err()
            .expect("an owner-masked replacement must refuse");
        assert_plain_error(error, R::ReadOnlyParent);
        assert_eq!(
            std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777,
            0o500
        );
        assert_eq!(
            std::fs::read(installed.join("sentinel")).unwrap(),
            b"replacement-bytes"
        );
        assert!(
            !installed.join("second").exists(),
            "the installed replacement must not gain the later suffix"
        );
        assert_eq!(
            std::fs::metadata(installed.join("sentinel"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
        assert_eq!(
            std::fs::metadata(&filtered).unwrap().permissions().mode() & 0o777,
            0o500
        );
        assert!(std::fs::read_dir(&filtered).unwrap().next().is_none());
        assert!(!database.exists());
        assert_eq!(std::fs::read_dir(&anchor).unwrap().count(), 2);
        assert_no_history_artifacts(&anchor);
        return;
    }
    if case == "anchor-reopen-permission" {
        let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
        let state_root = anchor.join("first").join("second");
        let selection_path = selection.path().to_path_buf();
        let (_hook, reached, proceed) = arm_platform_pause(
            &canonical_late_hook_path(&anchor, &state_root),
            PlatformBootstrapPausePoint::BeforeHandoff,
        );
        let opener = std::thread::spawn(move || selection.open_concurrent());
        reached
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("opener did not reach the canonical-anchor reopen barrier");

        let original_anchor_mode = std::fs::metadata(&anchor).unwrap().permissions().mode() & 0o777;
        assert_ne!(
            original_anchor_mode, 0o700,
            "the caller-owned anchor must not gain the exact suffix policy"
        );
        for created in [anchor.join("first"), state_root.clone()] {
            let metadata = std::fs::metadata(created).unwrap();
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        }
        std::fs::set_permissions(&anchor, std::fs::Permissions::from_mode(0o000)).unwrap();
        proceed.send(()).unwrap();

        let opened = opener.join().unwrap();
        std::fs::set_permissions(
            &anchor,
            std::fs::Permissions::from_mode(original_anchor_mode),
        )
        .unwrap();
        let error = opened
            .err()
            .expect("the inaccessible canonical-anchor reopen must refuse");
        assert_plain_error(error, R::ReadOnlyParent);
        assert_eq!(
            std::fs::metadata(&anchor).unwrap().permissions().mode() & 0o777,
            original_anchor_mode
        );
        for created in [anchor.join("first"), state_root.clone()] {
            let metadata = std::fs::metadata(created).unwrap();
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        }
        assert_eq!(std::fs::read_dir(&anchor).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(anchor.join("first")).unwrap().count(), 1);
        assert!(std::fs::read_dir(&state_root).unwrap().next().is_none());
        assert!(!selection_path.exists());
        assert_no_history_artifacts(&anchor);
        return;
    }
    if case == "handoff-mode-drift" {
        let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
        let state_root = anchor.join("first").join("second");
        let selection_path = selection.path().to_path_buf();
        let (_hook, reached, proceed) = arm_platform_pause(
            &canonical_late_hook_path(&anchor, &state_root),
            PlatformBootstrapPausePoint::BeforeHandoff,
        );
        let opener = std::thread::spawn(move || selection.open_concurrent());
        reached
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("opener did not reach the handoff mode-drift barrier");
        let first = anchor.join("first");
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o000)).unwrap();
        proceed.send(()).unwrap();

        let error = opener
            .join()
            .unwrap()
            .err()
            .expect("later exact-mode drift must refuse");
        assert_plain_error(error, R::Open);
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!selection_path.exists());
        assert_no_history_artifacts(&anchor);
        return;
    }
    if matches!(
        case.to_str(),
        Some(
            "inter-iteration-parent-mode-drift"
                | "inter-iteration-child-observation-mode-drift"
                | "post-open-child-observation-mode-drift"
        )
    ) {
        let _serial = PLATFORM_BOOTSTRAP_TEST_SERIAL.lock().unwrap();
        let state_root = anchor.join("first").join("second");
        let selection_path = selection.path().to_path_buf();
        let point = match case.to_str().unwrap() {
            "inter-iteration-parent-mode-drift" => {
                PlatformBootstrapPausePoint::BeforeHandoffParentCheck(1)
            }
            "inter-iteration-child-observation-mode-drift" => {
                PlatformBootstrapPausePoint::BeforeHandoffChildLookup(1)
            }
            "post-open-child-observation-mode-drift" => {
                PlatformBootstrapPausePoint::AfterHandoffChildOpen(1)
            }
            _ => unreachable!(),
        };
        let (_hook, reached, proceed) =
            arm_platform_pause(&canonical_late_hook_path(&anchor, &state_root), point);
        let opener = std::thread::spawn(move || selection.open_concurrent());
        reached
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("opener did not reach the inter-iteration handoff barrier");
        let first = anchor.join("first");
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o000)).unwrap();
        proceed.send(()).unwrap();

        let error = opener
            .join()
            .unwrap()
            .err()
            .expect("inter-iteration exact-mode drift must refuse");
        assert_plain_error(error, R::Open);
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!selection_path.exists());
        assert_no_history_artifacts(&anchor);
        return;
    }
    let error = selection.open_concurrent().err().unwrap();
    assert_plain_error(error, R::ReadOnlyParent);
    match case.to_str().unwrap() {
        "owner-masking-umask" => {
            let first = anchor.join("first");
            let metadata = std::fs::metadata(&first).unwrap();
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
            assert_eq!(metadata.permissions().mode() & 0o777, 0);
            assert!(!anchor.join("first/second").exists());
            assert_eq!(
                    unsafe { libc::umask(0o077) },
                    0o777,
                    "the isolated owner-masking child must retain its semantic umask until exit cleanup"
                );
        }
        "wrong-owner-anchor" | "read-only-anchor" => {
            assert!(std::fs::read_dir(&anchor).unwrap().next().is_none());
        }
        "inaccessible-anchor" => {
            assert!(!selection.path().exists());
        }
        other => panic!("unknown platform privilege case {other}"),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_platform_privilege_failures_are_typed_and_leave_no_store_artifacts() {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::CommandExt as _;

    fn chown(path: &std::path::Path, uid: u32, gid: u32) {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(path.as_ptr(), uid, gid) }, 0);
    }

    fn run(
        case: &str,
        directory: &tempfile::TempDir,
        anchor: &std::path::Path,
        drop_ids: bool,
        umask: Option<libc::mode_t>,
    ) {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .arg("sqlite::r2f0a_history_tests::selected_platform_privilege_process_helper")
            .arg("--exact")
            .arg("--nocapture")
            .env("A2A_BRIDGE_TEST_PLATFORM_PRIVILEGE_CASE", case)
            .env("A2A_BRIDGE_TEST_PLATFORM_PRIVILEGE_ANCHOR", anchor)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if drop_ids {
            command.uid(65_534).gid(65_534);
        }
        if let Some(mask) = umask {
            unsafe {
                command.pre_exec(move || {
                    libc::umask(mask);
                    Ok(())
                });
            }
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "platform privilege subprocess {case} failed in {}:\nstdout:\n{}\nstderr:\n{}",
            directory.path().display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let running_as_root = unsafe { libc::geteuid() } == 0;
    let ids = if running_as_root {
        (65_534, 65_534)
    } else {
        (unsafe { libc::geteuid() }, unsafe { libc::getegid() })
    };

    for mask in [0o022, 0o077] {
        let preserving_dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            preserving_dir.path(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let preserving_anchor = preserving_dir.path().join("anchor");
        std::fs::create_dir(&preserving_anchor).unwrap();
        if running_as_root {
            chown(&preserving_anchor, ids.0, ids.1);
        }
        run(
            "preserving-umask",
            &preserving_dir,
            &preserving_anchor,
            running_as_root,
            Some(mask),
        );
    }

    let umask_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(umask_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let umask_anchor = umask_dir.path().join("anchor");
    std::fs::create_dir(&umask_anchor).unwrap();
    if running_as_root {
        chown(&umask_anchor, ids.0, ids.1);
    }
    run(
        "owner-masking-umask",
        &umask_dir,
        &umask_anchor,
        running_as_root,
        Some(0o777),
    );

    let swap_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(swap_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let swap_anchor = swap_dir.path().join("anchor");
    std::fs::create_dir(&swap_anchor).unwrap();
    if running_as_root {
        chown(&swap_anchor, ids.0, ids.1);
    }
    run(
        "owner-masking-swap",
        &swap_dir,
        &swap_anchor,
        running_as_root,
        Some(0o277),
    );

    let anchor_reopen_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(
        anchor_reopen_dir.path(),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let anchor_reopen_anchor = anchor_reopen_dir.path().join("anchor");
    std::fs::create_dir(&anchor_reopen_anchor).unwrap();
    std::fs::set_permissions(
        &anchor_reopen_anchor,
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    if running_as_root {
        chown(&anchor_reopen_anchor, ids.0, ids.1);
    }
    run(
        "anchor-reopen-permission",
        &anchor_reopen_dir,
        &anchor_reopen_anchor,
        running_as_root,
        Some(0o022),
    );

    let handoff_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(handoff_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let handoff_anchor = handoff_dir.path().join("anchor");
    std::fs::create_dir(&handoff_anchor).unwrap();
    if running_as_root {
        chown(&handoff_anchor, ids.0, ids.1);
    }
    run(
        "handoff-mode-drift",
        &handoff_dir,
        &handoff_anchor,
        running_as_root,
        Some(0o022),
    );

    let inter_iteration_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(
        inter_iteration_dir.path(),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let inter_iteration_anchor = inter_iteration_dir.path().join("anchor");
    std::fs::create_dir(&inter_iteration_anchor).unwrap();
    if running_as_root {
        chown(&inter_iteration_anchor, ids.0, ids.1);
    }
    run(
        "inter-iteration-parent-mode-drift",
        &inter_iteration_dir,
        &inter_iteration_anchor,
        running_as_root,
        Some(0o022),
    );

    let child_observation_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(
        child_observation_dir.path(),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let child_observation_anchor = child_observation_dir.path().join("anchor");
    std::fs::create_dir(&child_observation_anchor).unwrap();
    if running_as_root {
        chown(&child_observation_anchor, ids.0, ids.1);
    }
    run(
        "inter-iteration-child-observation-mode-drift",
        &child_observation_dir,
        &child_observation_anchor,
        running_as_root,
        Some(0o022),
    );

    let post_open_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(post_open_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let post_open_anchor = post_open_dir.path().join("anchor");
    std::fs::create_dir(&post_open_anchor).unwrap();
    if running_as_root {
        chown(&post_open_anchor, ids.0, ids.1);
    }
    run(
        "post-open-child-observation-mode-drift",
        &post_open_dir,
        &post_open_anchor,
        running_as_root,
        Some(0o022),
    );

    let inaccessible_dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(
        inaccessible_dir.path(),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let inaccessible_anchor = inaccessible_dir.path().join("anchor");
    std::fs::create_dir(&inaccessible_anchor).unwrap();
    if running_as_root {
        chown(&inaccessible_anchor, ids.0, ids.1);
    }
    std::fs::set_permissions(&inaccessible_anchor, std::fs::Permissions::from_mode(0o000)).unwrap();
    run(
        "inaccessible-anchor",
        &inaccessible_dir,
        &inaccessible_anchor,
        running_as_root,
        None,
    );
    std::fs::set_permissions(&inaccessible_anchor, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(std::fs::read_dir(&inaccessible_anchor)
        .unwrap()
        .next()
        .is_none());

    if running_as_root {
        let wrong_dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(wrong_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let wrong_anchor = wrong_dir.path().join("anchor");
        std::fs::create_dir(&wrong_anchor).unwrap();
        run("wrong-owner-anchor", &wrong_dir, &wrong_anchor, true, None);

        let readonly_dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(readonly_dir.path(), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let readonly_anchor = readonly_dir.path().join("anchor");
        std::fs::create_dir(&readonly_anchor).unwrap();
        chown(&readonly_anchor, ids.0, ids.1);
        std::fs::set_permissions(&readonly_anchor, std::fs::Permissions::from_mode(0o500)).unwrap();
        run(
            "read-only-anchor",
            &readonly_dir,
            &readonly_anchor,
            true,
            None,
        );
    }
}

fn reservation() -> AttemptReservation {
    AttemptReservation {
        identity: bridge_core::ids::AttemptIdentity::initial().unwrap(),
        task_id: None,
        workflow: "code-review".into(),
        task_class: "review".into(),
        surface: ExecutionSurface::Offline,
        policy: "r2f0a".into(),
        workload_fingerprint: "shape_abc123".into(),
        started_ms: 1_000,
        workload_fingerprint_complete: true,
        prompt_acceptance: "not_dispatched".into(),
        pinned: false,
    }
}

#[test]
fn structured_history_node_schema_stores_each_uncapped_node_key_once() {
    let store = SqliteStore::open_in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_schema
                 WHERE type='table' AND name='workflow_attempt_node_terminals'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(sql.to_ascii_uppercase().contains("WITHOUT ROWID"));

    let indexes = {
        let mut statement = conn
            .prepare("PRAGMA index_list(workflow_attempt_node_terminals)")
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(indexes.len(), 1);
    let (index_name, unique, origin, partial) = &indexes[0];
    assert_eq!((*unique, origin.as_str(), *partial), (1, "pk", 0));

    let key_columns = {
        let mut statement = conn
            .prepare(&format!("PRAGMA index_xinfo({index_name})"))
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let key_columns = key_columns
        .into_iter()
        .filter(|(_, _, key)| *key == 1)
        .map(|(seq, name, _)| (seq, name))
        .collect::<Vec<_>>();
    assert_eq!(
        key_columns,
        vec![
            (0, Some("attempt_id".to_owned())),
            (1, Some("node_id".to_owned()))
        ]
    );
    let separately_rooted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema
                 WHERE type='index' AND tbl_name='workflow_attempt_node_terminals'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(separately_rooted, 0);
}

fn structured_history_reservation() -> bridge_core::workflow_history::AttemptReservationV2 {
    use bridge_core::execution_policy::{
        resolve_execution_policy_v1, ExecutionPolicyInvocationV1, FanOutPolicyV1,
        PolicyActivationV1, WorkflowControlDefaultsV1,
    };
    use bridge_core::workflow_history::{
        AttemptReservationV2, HistoryNodeReservationV1, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
    };

    let controls = resolve_execution_policy_v1(
        &WorkflowControlDefaultsV1 {
            fan_out: Some(FanOutPolicyV1::FailFast),
            ..WorkflowControlDefaultsV1::default()
        },
        &ExecutionPolicyInvocationV1::default(),
        false,
        PolicyActivationV1::Production,
    )
    .unwrap();
    AttemptReservationV2 {
        schema_version: WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
        reservation: reservation(),
        controls_json: String::from_utf8(controls.encode_canonical().unwrap()).unwrap(),
        controls_fingerprint: "controls-a".into(),
        expected_node_count: 2,
        nodes: vec![
            HistoryNodeReservationV1 {
                node: NodeId::parse("root").unwrap(),
                sorted_ordinal: 0,
            },
            HistoryNodeReservationV1 {
                node: NodeId::parse("synth").unwrap(),
                sorted_ordinal: 1,
            },
        ],
    }
}

fn structured_history_reservation_v3() -> bridge_core::workflow_history::AttemptReservationV3 {
    use bridge_core::execution_policy::{
        resolve_execution_policy_v1, ExecutionPolicyInvocationV1, FanOutPolicyV1,
        PolicyActivationV1, Sha256HexV1, WorkflowControlDefaultsV1,
    };
    use bridge_core::workflow_history::{
        AttemptReservationV3, HistoryNodeReservationV3, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
    };

    let controls = resolve_execution_policy_v1(
        &WorkflowControlDefaultsV1 {
            fan_out: Some(FanOutPolicyV1::FailFast),
            ..WorkflowControlDefaultsV1::default()
        },
        &ExecutionPolicyInvocationV1::default(),
        false,
        PolicyActivationV1::Production,
    )
    .unwrap();
    let controls_json = String::from_utf8(controls.encode_canonical().unwrap()).unwrap();
    let controls_fingerprint = format!(
        "controls-{}",
        Sha256HexV1::digest(controls_json.as_bytes()).as_str()
    );
    AttemptReservationV3 {
        schema_version: WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
        reservation: reservation(),
        controls_json,
        controls_fingerprint,
        workflow_snapshot_digest: Sha256HexV1::digest(b"sqlite-structured-history-v3-snapshot"),
        expected_node_count: 2,
        nodes: vec![
            HistoryNodeReservationV3 {
                node: NodeId::parse("root").unwrap(),
                sorted_ordinal: 0,
                resource_flight_id: bridge_core::resource_flight::ResourceFlightIdV1::parse(
                    format!("resource-flight-{}", "d".repeat(64)),
                )
                .unwrap(),
            },
            HistoryNodeReservationV3 {
                node: NodeId::parse("synth").unwrap(),
                sorted_ordinal: 1,
                resource_flight_id: bridge_core::resource_flight::ResourceFlightIdV1::parse(
                    format!("resource-flight-{}", "e".repeat(64)),
                )
                .unwrap(),
            },
        ],
    }
}

fn structured_history_reservation_with_ids(
    execution_id: &str,
    attempt_id: &str,
) -> bridge_core::workflow_history::AttemptReservationV2 {
    let mut reservation = structured_history_reservation();
    reservation.reservation.identity = bridge_core::ids::AttemptIdentity {
        execution_id: bridge_core::ids::ExecutionId::parse(execution_id).unwrap(),
        attempt_id: bridge_core::ids::AttemptId::parse(attempt_id).unwrap(),
        ordinal: 0,
        parent_attempt_id: None,
    };
    reservation
}

#[tokio::test]
async fn configured_v3_roster_survives_primary_and_unrelated_v2_mutation() {
    use bridge_core::execution_policy::{
        NodeCleanupRecordV2, NodeCleanupV2, NodePrimaryDispositionV1, NodePrimaryRecordV3,
        WorktreePreservationDispositionV1, WorktreePreservationResultV1,
    };
    use bridge_core::workflow_history::TerminalWrite;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-v3-roster.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let v3 = structured_history_reservation_v3();
    let v3_attempt = v3.reservation.identity.attempt_id.clone();
    store.reserve_v3(&v3).await.unwrap();

    let primary = NodePrimaryRecordV3 {
        schema_version: bridge_core::execution_policy::NODE_PRIMARY_RECORD_SCHEMA_V3,
        primary: NodePrimaryDispositionV1::Completed,
        cause: None,
        prompt_may_have_been_accepted: false,
        degraded_ancestry: false,
        policy_trigger_id: None,
    };
    let primary_json = String::from_utf8(primary.encode_canonical().unwrap()).unwrap();
    assert_eq!(
        store
            .commit_node_primary_v3(&v3_attempt, &NodeId::parse("root").unwrap(), &primary_json)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );

    let cleanup = NodeCleanupRecordV2 {
        schema_version: bridge_core::execution_policy::NODE_CLEANUP_RECORD_SCHEMA_V2,
        cleanup: NodeCleanupV2::Complete { duration_ms: 1 },
        preservation: WorktreePreservationResultV1 {
            disposition: WorktreePreservationDispositionV1::NotNeeded,
            custody_id: None,
            claim_digest: None,
        },
        collateral: None,
    };
    let cleanup_json = String::from_utf8(cleanup.encode_canonical().unwrap()).unwrap();
    assert_eq!(
        store
            .settle_node_cleanup_v3(&v3_attempt, &NodeId::parse("root").unwrap(), &cleanup_json,)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    assert_eq!(
        store
            .settle_node_cleanup_v3(&v3_attempt, &NodeId::parse("root").unwrap(), &cleanup_json,)
            .await
            .unwrap(),
        TerminalWrite::Replayed
    );
    let mut changed = cleanup;
    changed.cleanup = NodeCleanupV2::Complete { duration_ms: 2 };
    let changed_json = String::from_utf8(changed.encode_canonical().unwrap()).unwrap();
    assert_eq!(
        store
            .settle_node_cleanup_v3(&v3_attempt, &NodeId::parse("root").unwrap(), &changed_json,)
            .await
            .unwrap(),
        TerminalWrite::Conflict
    );
    let v2 = structured_history_reservation_with_ids(
        "exec-44444444444444444444444444444444",
        "attempt-55555555555555555555555555555555",
    );
    store.reserve_v2(&v2).await.unwrap();
}

#[tokio::test]
async fn configured_v3_roster_rejects_malformed_schema_and_roster() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let schema_directory = tempfile::tempdir().unwrap();
    let schema_path =
        canonical_fixture_path(&schema_directory.path().join("configured-v3-schema.sqlite"));
    {
        let store = SqliteStore::open_shared_history(&schema_path).unwrap();
        let v3 = structured_history_reservation_v3();
        store.reserve_v3(&v3).await.unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "UPDATE workflow_attempt_summaries
                 SET evidence_schema_version=1 WHERE attempt_id=?1",
            rusqlite::params![v3.reservation.identity.attempt_id.as_str()],
        )
        .unwrap();
    }
    let error =
        validate_history_allocation_path(&schema_path, HistoryAllocationKind::Configured, false)
            .unwrap_err();
    assert_eq!(error.reason, R::Corruption);

    let roster_directory = tempfile::tempdir().unwrap();
    let roster_path =
        canonical_fixture_path(&roster_directory.path().join("configured-v3-roster.sqlite"));
    {
        let store = SqliteStore::open_shared_history(&roster_path).unwrap();
        let v3 = structured_history_reservation_v3();
        store.reserve_v3(&v3).await.unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM workflow_history_mutation_reserve
                 WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3",
            rusqlite::params![
                v3.reservation.identity.attempt_id.as_str(),
                crate::history_accounting::MutationKindV2::CleanupSettlement.code(),
                0_i64,
            ],
        )
        .unwrap();
    }
    let error =
        validate_history_allocation_path(&roster_path, HistoryAllocationKind::Configured, false)
            .unwrap_err();
    assert_eq!(error.reason, R::Corruption);
}

#[tokio::test]
async fn sqlite_structured_history_reservation_and_node_commit_are_atomic() {
    use bridge_core::execution_policy::{
        ControlEventIdV1, FanOutPolicyNameV1, NodeCleanupDispositionV1, NodeCleanupV1,
        NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
        EXECUTION_POLICY_SCHEMA_V1,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    let reservation = structured_history_reservation();
    let attempt = reservation.reservation.identity.attempt_id.clone();
    store.reserve_v2(&reservation).await.unwrap();
    {
        let conn = store.conn.lock().unwrap();
        let rows: Vec<(String, i64, i64)> = conn
            .prepare(
                "SELECT node_id, length(terminal_json), terminal_reserve
                     FROM workflow_attempt_node_terminals
                     WHERE attempt_id=?1 ORDER BY node_id",
            )
            .unwrap()
            .query_map(rusqlite::params![attempt.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("root".into(), 2_048, 2_048),
                ("synth".into(), 2_048, 2_048)
            ]
        );
    }

    let empty = store
        .structured_evidence_v2(&attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(empty.reservation, reservation);
    assert!(empty.node_terminals.is_empty());
    assert!(empty.policy_trigger_json.is_none());

    let root = NodeId::parse("root").unwrap();
    let trigger = PolicyTriggerV1 {
        schema_version: EXECUTION_POLICY_SCHEMA_V1,
        id: ControlEventIdV1::for_attempt(&attempt, 0),
        node: PolicyNodeRefV1::from_node_id(0, root.as_str()),
        policy: FanOutPolicyNameV1::FailFast,
        grace_ms: None,
    };
    let node_terminal = NodeTerminalV1 {
        schema_version: EXECUTION_POLICY_SCHEMA_V1,
        primary: NodePrimaryDispositionV1::Failed,
        cleanup: NodeCleanupV1 {
            disposition: NodeCleanupDispositionV1::Complete,
            duration_ms: 1,
        },
        cause: None,
        prompt_may_have_been_accepted: true,
        degraded_ancestry: false,
        policy_trigger_id: Some(trigger.id.clone()),
    };
    let terminal_json = String::from_utf8(node_terminal.encode_canonical().unwrap()).unwrap();
    let trigger_json = String::from_utf8(trigger.encode_canonical().unwrap()).unwrap();
    assert_eq!(
        store
            .commit_node_terminal_v2(&attempt, &root, &terminal_json, Some(&trigger_json),)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    assert_eq!(
        store
            .commit_node_terminal_v2(&attempt, &root, &terminal_json, Some(&trigger_json),)
            .await
            .unwrap(),
        TerminalWrite::Replayed
    );
    let evidence = store
        .structured_evidence_v2(&attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(evidence.node_terminals.len(), 1);
    assert_eq!(evidence.node_terminals[0].node, root);
    assert_eq!(evidence.node_terminals[0].terminal_json, terminal_json);
    assert_eq!(
        evidence.policy_trigger_json.as_deref(),
        Some(trigger_json.as_str())
    );

    let mut summary = terminal();
    summary.outcome = "failed".into();
    summary.terminal_reason = "failed".into();
    summary.policy_trigger_json = Some(trigger_json.clone());
    summary.node_counts = NodeCounts {
        failed: 1,
        ..NodeCounts::default()
    };
    assert_eq!(
        store
            .terminalize(&attempt, &summary)
            .await
            .unwrap_err()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
        "the attempt summary cannot outrun an admitted node placeholder"
    );

    let synth = NodeId::parse("synth").unwrap();
    let synth_terminal = NodeTerminalV1 {
        schema_version: EXECUTION_POLICY_SCHEMA_V1,
        primary: NodePrimaryDispositionV1::Completed,
        cleanup: NodeCleanupV1 {
            disposition: NodeCleanupDispositionV1::Complete,
            duration_ms: 1,
        },
        cause: None,
        prompt_may_have_been_accepted: true,
        degraded_ancestry: true,
        policy_trigger_id: None,
    };
    let synth_json = String::from_utf8(synth_terminal.encode_canonical().unwrap()).unwrap();
    assert_eq!(
        store
            .commit_node_terminal_v2(&attempt, &synth, &synth_json, None)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    summary.node_counts.completed = 1;
    assert_eq!(
        store.terminalize(&attempt, &summary).await.unwrap(),
        TerminalWrite::Applied
    );
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_admission_materializes_measured_allocation_and_tickets() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-v2.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let reservation = structured_history_reservation();
    if let Err(error) = store.reserve_v2(&reservation).await {
        panic!(
            "configured V2 admission failed in phase {}: {error:?}",
            configured_v2_admission_phase(),
        );
    }
    let conn = store.conn.lock().unwrap();
    assert_eq!(
        validate_history_allocation_schema(&conn).unwrap(),
        HistoryAccountingSchema::V2,
    );
    let allocation = crate::history_accounting::read_allocation_v2(&conn)
        .unwrap()
        .unwrap();
    assert_eq!(allocation.slots_used, 1);
    assert_eq!(allocation.terminal_rows, 0);
    assert!(allocation.history_page_bytes > 0);
    assert_eq!(
        allocation.charged_bytes,
        allocation.checked_charge().unwrap()
    );
    let tickets = crate::history_accounting::read_mutation_tickets(&conn).unwrap();
    assert!(tickets.iter().any(|ticket| {
        ticket.attempt_id == reservation.reservation.identity.attempt_id.as_str()
            && ticket.kind == crate::history_accounting::MutationKindV2::NodeTerminal
            && ticket.ordinal == 1
    }));
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_lifecycle_consumes_exact_tickets_and_replay_is_read_only() {
    use bridge_core::attempt_activity::ActivityTally;
    use bridge_core::execution_policy::{
        ControlEventIdV1, FanOutPolicyNameV1, NodeCleanupDispositionV1, NodeCleanupV1,
        NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
        EXECUTION_POLICY_SCHEMA_V1,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-v2-lifecycle.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    {
        let conn = store.conn.lock().unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }
    let reservation = structured_history_reservation();
    let attempt = reservation.reservation.identity.attempt_id.clone();
    store.reserve_v2(&reservation).await.unwrap();

    let snapshot = || {
        let conn = store.conn.lock().unwrap();
        validate_tagged_history_allocation_v2(&conn, HistoryAllocationKind::Configured, false)
            .unwrap();
        (
            crate::history_accounting::read_allocation_v2(&conn)
                .unwrap()
                .unwrap(),
            crate::history_accounting::read_mutation_tickets(&conn).unwrap(),
        )
    };
    assert!(snapshot().0.wal_debt_bytes > 0);

    store
        .mark_prompt_acceptance(&attempt, "dispatch_uncertain")
        .await
        .unwrap();
    let after_prompt = snapshot();
    store
        .mark_prompt_acceptance(&attempt, "dispatch_uncertain")
        .await
        .unwrap();
    assert_eq!(
        snapshot(),
        after_prompt,
        "prompt replay must consume no ticket"
    );

    let root = NodeId::parse("root").unwrap();
    let trigger = PolicyTriggerV1 {
        schema_version: EXECUTION_POLICY_SCHEMA_V1,
        id: ControlEventIdV1::for_attempt(&attempt, 0),
        node: PolicyNodeRefV1::from_node_id(0, root.as_str()),
        policy: FanOutPolicyNameV1::FailFast,
        grace_ms: None,
    };
    let root_terminal = NodeTerminalV1 {
        schema_version: EXECUTION_POLICY_SCHEMA_V1,
        primary: NodePrimaryDispositionV1::Failed,
        cleanup: NodeCleanupV1 {
            disposition: NodeCleanupDispositionV1::Complete,
            duration_ms: 1,
        },
        cause: None,
        prompt_may_have_been_accepted: true,
        degraded_ancestry: false,
        policy_trigger_id: Some(trigger.id.clone()),
    };
    let root_json = String::from_utf8(root_terminal.encode_canonical().unwrap()).unwrap();
    let trigger_json = String::from_utf8(trigger.encode_canonical().unwrap()).unwrap();
    assert_eq!(
        store
            .commit_node_terminal_v2(&attempt, &root, &root_json, Some(&trigger_json))
            .await
            .unwrap(),
        TerminalWrite::Applied,
    );
    let after_root = snapshot();
    assert_eq!(
        store
            .commit_node_terminal_v2(&attempt, &root, &root_json, Some(&trigger_json))
            .await
            .unwrap(),
        TerminalWrite::Replayed,
    );
    assert_eq!(snapshot(), after_root, "node replay must consume no ticket");

    let synth = NodeId::parse("synth").unwrap();
    let synth_terminal = NodeTerminalV1 {
        schema_version: EXECUTION_POLICY_SCHEMA_V1,
        primary: NodePrimaryDispositionV1::Completed,
        cleanup: NodeCleanupV1 {
            disposition: NodeCleanupDispositionV1::Complete,
            duration_ms: 1,
        },
        cause: None,
        prompt_may_have_been_accepted: true,
        degraded_ancestry: true,
        policy_trigger_id: None,
    };
    let synth_json = String::from_utf8(synth_terminal.encode_canonical().unwrap()).unwrap();
    assert_eq!(
        store
            .commit_node_terminal_v2(&attempt, &synth, &synth_json, None)
            .await
            .unwrap(),
        TerminalWrite::Applied,
    );

    let mut summary = terminal();
    summary.outcome = "failed".into();
    summary.terminal_reason = "failed".into();
    summary.prompt_acceptance = "dispatch_uncertain".into();
    summary.cleanup_disposition = "pending".into();
    summary.node_counts = NodeCounts {
        completed: 1,
        failed: 1,
        ..NodeCounts::default()
    };
    summary.policy_trigger_json = Some(trigger_json);
    assert_eq!(
        store.terminalize(&attempt, &summary).await.unwrap(),
        TerminalWrite::Applied,
    );
    assert_eq!(
        store.settle_cleanup(&attempt, "complete").await.unwrap(),
        TerminalWrite::Applied,
    );
    let after_cleanup = snapshot();
    assert_eq!(
        store.settle_cleanup(&attempt, "complete").await.unwrap(),
        TerminalWrite::Replayed,
    );
    assert_eq!(
        snapshot(),
        after_cleanup,
        "cleanup replay must consume no ticket"
    );

    let tally = ActivityTally {
        activity: 1,
        meaningful_progress: 1,
        ..ActivityTally::default()
    };
    store.record_activity_tally(&attempt, &tally).await.unwrap();
    let after_activity = snapshot();
    store.record_activity_tally(&attempt, &tally).await.unwrap();
    assert_eq!(
        snapshot(),
        after_activity,
        "activity replay must consume no ticket"
    );

    assert!(store.set_pinned(&attempt, true).await.unwrap());
    assert!(!store.set_pinned(&attempt, true).await.unwrap());
    assert!(
        store
            .structured_evidence_v2(&attempt)
            .await
            .unwrap()
            .unwrap()
            .reservation
            .reservation
            .pinned
    );
    assert!(store.set_pinned(&attempt, false).await.unwrap());
    let (_, tickets) = snapshot();
    assert_eq!(
        tickets
            .iter()
            .filter(|ticket| {
                ticket.attempt_id == crate::history_accounting::OPERATOR_TICKET_OWNER
                    && ticket.kind == crate::history_accounting::MutationKindV2::PinChange
            })
            .count(),
        2,
    );
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_boot_reconciliation_consumes_one_closed_ticket() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-v2-recovery.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let reservation = structured_history_reservation();
    let attempt = reservation.reservation.identity.attempt_id.clone();
    store.reserve_v2(&reservation).await.unwrap();
    assert_eq!(store.interrupt_active(3_000).await.unwrap(), 1);

    let conn = store.conn.lock().unwrap();
    validate_tagged_history_allocation_v2(&conn, HistoryAllocationKind::Configured, false).unwrap();
    let tickets = crate::history_accounting::read_mutation_tickets(&conn).unwrap();
    let boot = tickets
        .iter()
        .find(|ticket| {
            ticket.attempt_id == attempt.as_str()
                && ticket.kind == crate::history_accounting::MutationKindV2::BootReconciliation
        })
        .unwrap();
    assert_ne!(boot.state, crate::history_accounting::TICKET_STATE_RESERVED);
    assert!(tickets
        .iter()
        .find(|ticket| {
            ticket.attempt_id == attempt.as_str()
                && ticket.kind == crate::history_accounting::MutationKindV2::NodeTerminal
                && ticket.state == crate::history_accounting::TICKET_STATE_RESERVED
        })
        .is_none());
    let status: String = conn
        .query_row(
            "SELECT status FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![attempt.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "terminal");
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_retention_rolls_back_then_renews_maintenance_ticket() {
    use bridge_core::workflow_history::{LedgerUnavailableReason as R, RETENTION_DAYS};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-v2-retention.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let old = structured_history_reservation_with_ids(
        "exec-e1111111111111111111111111111111",
        "attempt-e1111111111111111111111111111111",
    );
    let old_id = old.reservation.identity.attempt_id.clone();
    store.reserve_v2(&old).await.unwrap();
    assert_eq!(store.interrupt_active(2_000).await.unwrap(), 1);

    let before = {
        let conn = store.conn.lock().unwrap();
        (
            crate::history_accounting::read_allocation_v2(&conn)
                .unwrap()
                .unwrap(),
            crate::history_accounting::read_mutation_tickets(&conn).unwrap(),
        )
    };
    let mut replacement = structured_history_reservation_with_ids(
        old.reservation.identity.execution_id.as_str(),
        "attempt-e2222222222222222222222222222222",
    );
    replacement.reservation.identity.ordinal = 1;
    replacement.reservation.identity.parent_attempt_id = Some(old_id.clone());
    replacement.reservation.started_ms = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    arm_history_mutation_failpoint(&store, &old_id, HistoryMutationFailpointKind::RetentionIo);
    assert_eq!(
        store.reserve_v2(&replacement).await.unwrap_err().reason,
        R::Io
    );
    {
        let conn = store.conn.lock().unwrap();
        assert_eq!(
            (
                crate::history_accounting::read_allocation_v2(&conn)
                    .unwrap()
                    .unwrap(),
                crate::history_accounting::read_mutation_tickets(&conn).unwrap(),
            ),
            before,
            "retention failpoint must roll back rows, tickets, and allocation",
        );
    }

    store.reserve_v2(&replacement).await.unwrap();
    let conn = store.conn.lock().unwrap();
    validate_tagged_history_allocation_v2(&conn, HistoryAllocationKind::Configured, false).unwrap();
    let old_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![old_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let old_tickets: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_history_mutation_reserve WHERE attempt_id=?1",
            rusqlite::params![old_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!((old_rows, old_tickets), (0, 0));
    let tickets = crate::history_accounting::read_mutation_tickets(&conn).unwrap();
    assert_eq!(
        tickets
            .iter()
            .filter(|ticket| {
                ticket.attempt_id == crate::history_accounting::MAINTENANCE_TICKET_OWNER
                    && ticket.state == crate::history_accounting::TICKET_STATE_RESERVED
            })
            .count(),
        1,
    );
    assert!(tickets.iter().any(|ticket| {
        ticket.attempt_id == crate::history_accounting::MAINTENANCE_TICKET_OWNER
            && ticket.ordinal == 1
    }));
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_retention_reclaims_migrated_legacy_terminal_without_tickets() {
    use bridge_core::workflow_history::{WorkflowHistoryStore as _, RETENTION_DAYS};

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-v2-legacy-retention.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let legacy = reservation_with_ids(
        "exec-ea111111111111111111111111111111",
        "attempt-ea111111111111111111111111111111",
    );
    let legacy_id = legacy.identity.attempt_id.clone();
    store.reserve(&legacy).await.unwrap();
    store.terminalize(&legacy_id, &terminal()).await.unwrap();

    let migration = structured_history_reservation_with_ids(
        "exec-ea222222222222222222222222222222",
        "attempt-ea222222222222222222222222222222",
    );
    store.reserve_v2(&migration).await.unwrap();
    assert_eq!(store.interrupt_active(4_000).await.unwrap(), 1);
    {
        let connection = store.conn.lock().unwrap();
        let legacy_state: (i64, i64) = connection
            .query_row(
                "SELECT evidence_schema_version,
                            (SELECT COUNT(*) FROM workflow_history_mutation_reserve
                             WHERE attempt_id=?1)
                     FROM workflow_attempt_summaries WHERE attempt_id=?1",
                rusqlite::params![legacy_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(legacy_state, (0, 0));
    }

    let mut replacement = structured_history_reservation_with_ids(
        "exec-ea333333333333333333333333333333",
        "attempt-ea333333333333333333333333333333",
    );
    replacement.reservation.started_ms = 4_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    let replacement_id = replacement.reservation.identity.attempt_id.clone();
    store.reserve_v2(&replacement).await.unwrap();

    assert!(store.attempt(&legacy_id).await.unwrap().is_none());
    assert!(store.attempt(&replacement_id).await.unwrap().is_some());
    validate_tagged_history_allocation_v2(
        &store.conn.lock().unwrap(),
        HistoryAllocationKind::Configured,
        false,
    )
    .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_migrated_legacy_with_structured_sidecar_remains_corruption() {
    use bridge_core::workflow_history::{LedgerUnavailableReason as R, WorkflowHistoryStore as _};

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-v2-malformed-legacy-sidecar.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let legacy = reservation_with_ids(
        "exec-eb111111111111111111111111111111",
        "attempt-eb111111111111111111111111111111",
    );
    let legacy_id = legacy.identity.attempt_id.clone();
    store.reserve(&legacy).await.unwrap();
    store.terminalize(&legacy_id, &terminal()).await.unwrap();
    {
        let connection = store.conn.lock().unwrap();
        connection
            .execute(
                "UPDATE workflow_attempt_summaries
                     SET structured_reservation_json='{}'
                     WHERE attempt_id=?1 AND evidence_schema_version=0",
                rusqlite::params![legacy_id.as_str()],
            )
            .unwrap();
    }
    let before = allocation_fixture_snapshot(&path);
    let migration = structured_history_reservation_with_ids(
        "exec-eb222222222222222222222222222222",
        "attempt-eb222222222222222222222222222222",
    );

    assert_eq!(
        store.reserve_v2(&migration).await.unwrap_err().reason,
        R::Corruption
    );
    assert_eq!(allocation_fixture_snapshot(&path), before);
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_ticketless_structured_terminal_remains_corruption() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-v2-ticketless-structured.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let reservation = structured_history_reservation_with_ids(
        "exec-ea444444444444444444444444444444",
        "attempt-ea444444444444444444444444444444",
    );
    let attempt = reservation.reservation.identity.attempt_id.clone();
    store.reserve_v2(&reservation).await.unwrap();
    assert_eq!(store.interrupt_active(4_000).await.unwrap(), 1);
    drop(store);

    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "DELETE FROM workflow_history_mutation_reserve WHERE attempt_id=?1",
            rusqlite::params![attempt.as_str()],
        )
        .unwrap();
    drop(connection);
    let before = allocation_fixture_snapshot(&path);

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("structured evidence may not lose its mutation tickets");
    assert_eq!(error.reason, R::Corruption);
    assert_eq!(allocation_fixture_snapshot(&path), before);
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_rejects_arbitrary_trigger_name_on_history_root_without_writes() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-v2-history-trigger.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let reservation = structured_history_reservation_with_ids(
        "exec-ea555555555555555555555555555555",
        "attempt-ea555555555555555555555555555555",
    );
    store.reserve_v2(&reservation).await.unwrap();
    assert_eq!(store.interrupt_active(4_000).await.unwrap(), 1);
    drop(store);

    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE unrelated_history_audit(value TEXT NOT NULL);
                 CREATE TRIGGER audit_any_name
                 AFTER DELETE ON workflow_attempt_summaries
                 BEGIN
                     INSERT INTO unrelated_history_audit(value) VALUES(OLD.attempt_id);
                 END;",
        )
        .unwrap();
    drop(connection);
    let before = allocation_fixture_snapshot(&path);

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("a trigger targeting an allocation root must be rejected");
    assert_eq!(error.reason, R::Migration);
    assert_eq!(allocation_fixture_snapshot(&path), before);
    let audit_rows: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM unrelated_history_audit", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(audit_rows, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_rejects_outside_child_foreign_key_to_history_root_without_writes() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-v2-reverse-foreign-key.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let reservation = structured_history_reservation_with_ids(
        "exec-ea666666666666666666666666666666",
        "attempt-ea666666666666666666666666666666",
    );
    let attempt = reservation.reservation.identity.attempt_id.clone();
    store.reserve_v2(&reservation).await.unwrap();
    assert_eq!(store.interrupt_active(4_000).await.unwrap(), 1);
    drop(store);

    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE unrelated_history_child(
                     attempt_id TEXT PRIMARY KEY
                         REFERENCES workflow_attempt_summaries(attempt_id) ON DELETE CASCADE
                 );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO unrelated_history_child(attempt_id) VALUES(?1)",
            rusqlite::params![attempt.as_str()],
        )
        .unwrap();
    drop(connection);
    let before = allocation_fixture_snapshot(&path);

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("an outside child referencing an allocation root must be rejected");
    assert_eq!(error.reason, R::Migration);
    assert_eq!(allocation_fixture_snapshot(&path), before);
    let child_rows: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM unrelated_history_child", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(child_rows, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_post_materialization_capacity_reclaims_then_retries() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-v2-capacity-retention.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let old = structured_history_reservation_with_ids(
        "exec-e3111111111111111111111111111111",
        "attempt-e3111111111111111111111111111111",
    );
    let old_id = old.reservation.identity.attempt_id.clone();
    store.reserve_v2(&old).await.unwrap();
    assert_eq!(store.interrupt_active(2_000).await.unwrap(), 1);

    let replacement = structured_history_reservation_with_ids(
        "exec-e3222222222222222222222222222222",
        "attempt-e3222222222222222222222222222222",
    );
    let replacement_id = replacement.reservation.identity.attempt_id.clone();
    arm_history_mutation_failpoint(
        &store,
        &replacement_id,
        HistoryMutationFailpointKind::AdmissionCapacity,
    );
    store.reserve_v2(&replacement).await.unwrap();

    let conn = store.conn.lock().unwrap();
    validate_tagged_history_allocation_v2(&conn, HistoryAllocationKind::Configured, false).unwrap();
    let counts: (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM workflow_history_mutation_reserve WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM attempt_identities WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?2)",
            rusqlite::params![old_id.as_str(), replacement_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        counts,
        (0, 0, 1, 1),
        "the failed admission must roll back before one eligible victim is retained",
    );
    let reserved_maintenance: (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), MAX(ordinal)
                 FROM workflow_history_mutation_reserve
                 WHERE attempt_id=?1 AND mutation_kind=?2 AND state=?3",
            rusqlite::params![
                crate::history_accounting::MAINTENANCE_TICKET_OWNER,
                crate::history_accounting::MutationKindV2::Retention.code(),
                crate::history_accounting::TICKET_STATE_RESERVED,
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(reserved_maintenance, (1, 1));
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_refuses_legacy_reservation_without_mutating_authority() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-v2-legacy-refusal.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    store
        .reserve_v2(&structured_history_reservation_with_ids(
            "exec-e4111111111111111111111111111111",
            "attempt-e4111111111111111111111111111111",
        ))
        .await
        .unwrap();
    let legacy = reservation_with_ids(
        "exec-e4222222222222222222222222222222",
        "attempt-e4222222222222222222222222222222",
    );
    assert_eq!(
        store.reserve(&legacy).await.unwrap_err().reason,
        R::UnsupportedConfiguration,
    );

    let conn = store.conn.lock().unwrap();
    assert_eq!(
        validate_history_allocation_schema(&conn).unwrap(),
        HistoryAccountingSchema::V2,
    );
    let unauthorized_rows: (i64, i64) = conn
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM attempt_identities WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1)",
            rusqlite::params![legacy.identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(unauthorized_rows, (0, 0));
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_wal_debt_is_sticky_until_a_complete_reset_and_spill_restores() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-v2-wal-debt.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let prior_spill = {
        let conn = store.conn.lock().unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        conn.execute_batch("PRAGMA busy_timeout=25; PRAGMA cache_spill=777;")
            .unwrap();
        conn.query_row("PRAGMA cache_spill", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_ne!(prior_spill, 0);

    let reservation = structured_history_reservation();
    let attempt = reservation.reservation.identity.attempt_id.clone();
    store.reserve_v2(&reservation).await.unwrap();
    let admission_debt = crate::history_accounting::read_allocation_v2(&store.conn.lock().unwrap())
        .unwrap()
        .unwrap()
        .wal_debt_bytes;
    assert!(admission_debt > 0);

    let reader = rusqlite::Connection::open_with_flags(
        store.history_path.as_ref().unwrap(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    reader.execute_batch("BEGIN;").unwrap();
    let _: i64 = reader
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries",
            [],
            |row| row.get(0),
        )
        .unwrap();

    store
        .mark_prompt_acceptance(&attempt, "dispatch_uncertain")
        .await
        .unwrap();
    let pinned_reader_allocation = {
        let conn = store.conn.lock().unwrap();
        assert_eq!(
            conn.query_row("PRAGMA cache_spill", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            prior_spill,
        );
        validate_tagged_history_allocation_v2(&conn, HistoryAllocationKind::Configured, false)
            .unwrap();
        crate::history_accounting::read_allocation_v2(&conn)
            .unwrap()
            .unwrap()
    };
    assert!(pinned_reader_allocation.wal_debt_bytes > admission_debt);

    reader.execute_batch("COMMIT;").unwrap();
    drop(reader);
    assert!(store.set_pinned(&attempt, true).await.unwrap());
    let conn = store.conn.lock().unwrap();
    assert_eq!(
        conn.query_row("PRAGMA cache_spill", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        prior_spill,
    );
    validate_tagged_history_allocation_v2(&conn, HistoryAllocationKind::Configured, false).unwrap();
    let tickets = crate::history_accounting::read_mutation_tickets(&conn).unwrap();
    assert_eq!(
        tickets
            .iter()
            .filter(|ticket| { ticket.state == crate::history_accounting::TICKET_STATE_WAL_DEBT })
            .count(),
        1,
        "the first mutation after a complete reset replaces, rather than clears, debt",
    );
    let reset_allocation = crate::history_accounting::read_allocation_v2(&conn)
        .unwrap()
        .unwrap();
    assert!(reset_allocation.wal_debt_bytes < pinned_reader_allocation.wal_debt_bytes);
}

#[test]
fn configured_history_full_auto_vacuum_refuses_before_schema_bytes_change() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-full-auto-vacuum.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA auto_vacuum=FULL;
                 VACUUM;
                 CREATE TABLE unrelated_primary(id INTEGER PRIMARY KEY, payload BLOB);
                 INSERT INTO unrelated_primary(payload) VALUES(zeroblob(8192));",
        )
        .unwrap();
        assert_eq!(
            conn.query_row("PRAGMA auto_vacuum", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1,
        );
    }
    let before = std::fs::read(&path).unwrap();
    let error = match SqliteStore::open_shared_history(&path) {
        Ok(_) => panic!("FULL auto-vacuum must refuse configured history"),
        Err(error) => error,
    };
    assert_eq!(error.reason, R::UnsupportedConfiguration);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let history_tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema
                 WHERE type='table' AND name LIKE 'workflow_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(history_tables, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn configured_history_incremental_vacuum_is_authorizer_denied() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-incremental-auto-vacuum.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM;")
            .unwrap();
        assert_eq!(
            conn.query_row("PRAGMA auto_vacuum", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            2,
        );
    }
    let store = SqliteStore::open_shared_history(&path).unwrap();
    store
        .reserve_v2(&structured_history_reservation())
        .await
        .unwrap();
    let before = std::fs::read(store.history_path.as_ref().unwrap()).unwrap();
    let error = store
        .conn
        .lock()
        .unwrap()
        .execute_batch("PRAGMA incremental_vacuum")
        .unwrap_err();
    assert!(matches!(
        error,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::AuthorizationForStatementDenied,
                ..
            },
            _
        )
    ));
    assert_eq!(
        std::fs::read(store.history_path.as_ref().unwrap()).unwrap(),
        before,
    );
}

#[tokio::test(flavor = "current_thread")]
async fn configured_history_memory_and_off_journals_refuse_before_admission() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for mode in ["MEMORY", "OFF"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .join(format!("configured-unsupported-journal-{mode}.sqlite"));
        let store = SqliteStore::open_shared_history(&path).unwrap();
        {
            let conn = store.conn.lock().unwrap();
            let applied: String = conn
                .query_row(&format!("PRAGMA journal_mode={mode}"), [], |row| row.get(0))
                .unwrap();
            assert_eq!(applied, mode.to_ascii_lowercase());
        }
        assert_eq!(
            store
                .reserve_v2(&structured_history_reservation())
                .await
                .unwrap_err()
                .reason,
            R::UnsupportedConfiguration,
        );
        let conn = store.conn.lock().unwrap();
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
        assert_eq!(
            validate_history_allocation_schema(&conn).unwrap(),
            HistoryAccountingSchema::V1,
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_measures_one_mebibyte_node_id_and_excludes_primary_roots() {
    use bridge_core::execution_policy::{
        resolve_execution_policy_v1, ExecutionPolicyInvocationV1, FanOutPolicyV1,
        PolicyActivationV1, WorkflowControlDefaultsV1,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-v2-long-node.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA page_size=512;
                 VACUUM;
                 CREATE TABLE unrelated_primary(id INTEGER PRIMARY KEY, payload BLOB);
                 INSERT INTO unrelated_primary(payload) VALUES(zeroblob(2097152));",
        )
        .unwrap();
        assert_eq!(
            conn.query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            512,
        );
    }

    let store = SqliteStore::open_shared_history(&path).unwrap();
    {
        let conn = store.conn.lock().unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }
    let migration_attempt = structured_history_reservation_with_ids(
        "exec-f1111111111111111111111111111111",
        "attempt-f1111111111111111111111111111111",
    );
    store.reserve_v2(&migration_attempt).await.unwrap();
    assert_eq!(store.interrupt_active(3_000).await.unwrap(), 1);
    store
        .record_activity_tally(
            &migration_attempt.reservation.identity.attempt_id,
            &bridge_core::attempt_activity::ActivityTally::default(),
        )
        .await
        .unwrap();
    let mut reservation = structured_history_reservation();
    let controls = resolve_execution_policy_v1(
        &WorkflowControlDefaultsV1 {
            fan_out: Some(FanOutPolicyV1::BoundedIndependent),
            ..WorkflowControlDefaultsV1::default()
        },
        &ExecutionPolicyInvocationV1::default(),
        false,
        PolicyActivationV1::Production,
    )
    .unwrap();
    reservation.controls_json = String::from_utf8(controls.encode_canonical().unwrap()).unwrap();
    let node_text = format!("n{}", "a".repeat(1024 * 1024 - 1));
    reservation.expected_node_count = 1;
    reservation.nodes = vec![bridge_core::workflow_history::HistoryNodeReservationV1 {
        node: NodeId::parse(node_text.clone()).unwrap(),
        sorted_ordinal: 0,
    }];
    if let Err(error) = store.reserve_v2(&reservation).await {
        panic!(
            "long-node admission failed in phase {}: {error:?}",
            configured_v2_admission_phase(),
        );
    }

    let conn = store.conn.lock().unwrap();
    validate_tagged_history_allocation_v2(&conn, HistoryAllocationKind::Configured, false).unwrap();
    let allocation = crate::history_accounting::read_allocation_v2(&conn)
        .unwrap()
        .unwrap();
    let measured = crate::history_accounting::measure_history_pages(&conn).unwrap();
    assert_eq!(allocation.history_page_bytes, measured.bytes);
    assert!(
        measured.pages > 2_000,
        "overflow pages must be physically measured"
    );
    let persisted_node_len: i64 = conn
        .query_row(
            "SELECT length(node_id) FROM workflow_attempt_node_terminals
                 WHERE attempt_id=?1",
            rusqlite::params![reservation.reservation.identity.attempt_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        usize::try_from(persisted_node_len).unwrap(),
        node_text.len()
    );
    let unrelated_bytes: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(pgsize), 0) FROM dbstat('main')
                 WHERE name='unrelated_primary'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(unrelated_bytes >= 2 * 1024 * 1024);
    let combined = allocation
        .history_page_bytes
        .checked_add(u64::try_from(unrelated_bytes).unwrap())
        .unwrap();
    assert!(combined > allocation.history_page_bytes);
    let all_dbstat_bytes: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(pgsize), 0) FROM dbstat('main')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(u64::try_from(all_dbstat_bytes).unwrap() >= combined);
    let longest_ticket_owner: i64 = conn
        .query_row(
            "SELECT MAX(length(attempt_id)) FROM workflow_history_mutation_reserve",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(longest_ticket_owner <= 64);
}

#[tokio::test(flavor = "current_thread")]
async fn configured_v2_long_node_capacity_refusal_rolls_back_every_v2_artifact() {
    use bridge_core::execution_policy::{
        resolve_execution_policy_v1, ExecutionPolicyInvocationV1, FanOutPolicyV1,
        PolicyActivationV1, WorkflowControlDefaultsV1,
    };
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-v2-long-node-refusal.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA page_size=512; VACUUM;").unwrap();
    }
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let mut reservation = structured_history_reservation();
    let controls = resolve_execution_policy_v1(
        &WorkflowControlDefaultsV1 {
            fan_out: Some(FanOutPolicyV1::BoundedIndependent),
            ..WorkflowControlDefaultsV1::default()
        },
        &ExecutionPolicyInvocationV1::default(),
        false,
        PolicyActivationV1::Production,
    )
    .unwrap();
    reservation.controls_json = String::from_utf8(controls.encode_canonical().unwrap()).unwrap();
    reservation.expected_node_count = 1;
    reservation.nodes = vec![bridge_core::workflow_history::HistoryNodeReservationV1 {
        node: NodeId::parse(format!("n{}", "a".repeat(1024 * 1024 - 1))).unwrap(),
        sorted_ordinal: 0,
    }];
    assert_eq!(
        store.reserve_v2(&reservation).await.unwrap_err().reason,
        R::CapacityProtected,
    );
    let conn = store.conn.lock().unwrap();
    assert_eq!(
        validate_history_allocation_schema(&conn).unwrap(),
        HistoryAccountingSchema::V1,
    );
    let counts: (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT
                    (SELECT COUNT(*) FROM attempt_identities),
                    (SELECT COUNT(*) FROM workflow_attempt_summaries),
                    (SELECT COUNT(*) FROM workflow_attempt_node_terminals),
                    (SELECT COUNT(*) FROM workflow_history_mutation_reserve)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(counts, (0, 0, 0, 0));
}

#[tokio::test]
async fn sqlite_boot_reconciliation_completes_structured_map_and_retains_trigger() {
    use bridge_core::execution_policy::{
        ControlEventIdV1, FanOutPolicyNameV1, NodeCleanupDispositionV1, NodeCleanupV1,
        NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
        EXECUTION_POLICY_SCHEMA_V1,
    };

    let store = SqliteStore::open_in_memory().unwrap();
    let reservation = structured_history_reservation();
    let attempt = reservation.reservation.identity.attempt_id.clone();
    store.reserve_v2(&reservation).await.unwrap();
    let root = NodeId::parse("root").unwrap();
    let trigger = PolicyTriggerV1 {
        schema_version: EXECUTION_POLICY_SCHEMA_V1,
        id: ControlEventIdV1::for_attempt(&attempt, 0),
        node: PolicyNodeRefV1::from_node_id(0, root.as_str()),
        policy: FanOutPolicyNameV1::FailFast,
        grace_ms: None,
    };
    let root_terminal = NodeTerminalV1 {
        schema_version: EXECUTION_POLICY_SCHEMA_V1,
        primary: NodePrimaryDispositionV1::Failed,
        cleanup: NodeCleanupV1 {
            disposition: NodeCleanupDispositionV1::Complete,
            duration_ms: 1,
        },
        cause: None,
        prompt_may_have_been_accepted: true,
        degraded_ancestry: false,
        policy_trigger_id: Some(trigger.id.clone()),
    };
    let terminal_json = String::from_utf8(root_terminal.encode_canonical().unwrap()).unwrap();
    let trigger_json = String::from_utf8(trigger.encode_canonical().unwrap()).unwrap();
    assert_eq!(
        store
            .commit_node_terminal_v2(&attempt, &root, &terminal_json, Some(&trigger_json),)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );

    assert_eq!(store.interrupt_active(3_000).await.unwrap(), 1);
    let evidence = store
        .structured_evidence_v2(&attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(evidence.node_terminals.len(), 2);
    let synth = evidence
        .node_terminals
        .iter()
        .find(|terminal| terminal.node.as_str() == "synth")
        .unwrap();
    let synth = NodeTerminalV1::decode_canonical(synth.terminal_json.as_bytes()).unwrap();
    assert_eq!(synth.primary, NodePrimaryDispositionV1::InterruptedLegacy);
    assert_eq!(
        synth.cleanup.disposition,
        NodeCleanupDispositionV1::UnknownLegacy
    );
    assert_eq!(
        evidence.policy_trigger_json.as_deref(),
        Some(trigger_json.as_str())
    );
    let attempt_row = store.attempt(&attempt).await.unwrap().unwrap();
    let terminal = attempt_row.terminal.unwrap();
    assert_eq!(terminal.outcome, "interrupted");
    assert_eq!(terminal.node_counts.failed, 1);
    assert_eq!(
        terminal.policy_trigger_json.as_deref(),
        Some(trigger_json.as_str())
    );
}

fn reservation_with_ids(execution_id: &str, attempt_id: &str) -> AttemptReservation {
    let mut row = reservation();
    row.identity = bridge_core::ids::AttemptIdentity {
        execution_id: bridge_core::ids::ExecutionId::parse(execution_id).unwrap(),
        attempt_id: bridge_core::ids::AttemptId::parse(attempt_id).unwrap(),
        ordinal: 0,
        parent_attempt_id: None,
    };
    row
}

fn child_reservation() -> AttemptReservation {
    reservation_with_ids(
        "exec-11111111111111111111111111111111",
        "attempt-22222222222222222222222222222222",
    )
}

fn parent_reservation() -> AttemptReservation {
    reservation_with_ids(
        "exec-33333333333333333333333333333333",
        "attempt-44444444444444444444444444444444",
    )
}

fn primary_task_record(
    id: &bridge_core::ids::TaskId,
    ms: i64,
) -> bridge_core::task_store::TaskRecord {
    bridge_core::task_store::TaskRecord {
        id: id.clone(),
        workflow: "code-review".into(),
        status: bridge_core::task_store::TaskRecordStatus::Working,
        result: None,
        error: None,
        created_ms: ms,
        updated_ms: ms,
        last_artifact_ms: None,
        input: String::new(),
        workflow_spec_json: None,
        resume_attempts: 0,
        session_cwd: None,
        batch_id: None,
        item_id: None,
        artifacts_purged_at: None,
    }
}

fn attempt_lock_path(path: &std::path::Path, row: &AttemptReservation) -> std::path::PathBuf {
    history_attempt_lock_dir(path).join(format!("{}.lock", row.identity.attempt_id.as_str()))
}

fn arm_history_mutation_failpoint(
    store: &SqliteStore,
    attempt_id: &bridge_core::ids::AttemptId,
    kind: HistoryMutationFailpointKind,
) {
    let failpoint = HistoryMutationFailpoint {
        path: store.history_path.clone().unwrap(),
        attempt_id: attempt_id.as_str().to_owned(),
        kind,
    };
    let inserted = HISTORY_MUTATION_FAILPOINTS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(failpoint);
    assert!(inserted, "an identical history mutation failpoint leaked");
}

fn insert_configured_fixture_rows(conn: &rusqlite::Connection, slots: u64) {
    let slots = i64::try_from(slots).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    conn.execute(
        "WITH RECURSIVE fill(n) AS (
                 VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
             )
             INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface,
                 history_disposition)
             SELECT printf('attempt-b1-fill-%017d', n),
                    printf('exec-b1-fill-%020d', n), 0, NULL, 'offline', 1
             FROM fill",
        rusqlite::params![slots],
    )
    .unwrap();
    conn.execute(
        "WITH RECURSIVE fill(n) AS (
                 VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
             )
             INSERT INTO workflow_attempt_summaries(
                 attempt_id, execution_id, ordinal, workflow, task_class, surface,
                 policy, workload_fingerprint, started_ms, status, prompt_acceptance,
                 pinned, charged_bytes, reservation_json)
             SELECT printf('attempt-b1-fill-%017d', n),
                    printf('exec-b1-fill-%020d', n), 0, 'fixture', 'fixture',
                    'offline', 'r2f0a', 'shape-fixture', 1, 'active',
                    'not_dispatched', 0, 16384, '{}'
             FROM fill",
        rusqlite::params![slots],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
             SELECT attempt_id, 1024 FROM workflow_attempt_summaries",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE workflow_history_allocation
             SET charged_bytes=?1, slots_used=?2, terminal_rows=0
             WHERE singleton=1",
        rusqlite::params![slots * 17_408, slots],
    )
    .unwrap();
    conn.execute_batch("COMMIT;").unwrap();
}

struct PlatformFixtureRow {
    reservation: AttemptReservation,
    terminal: AttemptTerminal,
    reservation_json: String,
    terminal_json: String,
}

fn platform_fixture_row(index: u64) -> PlatformFixtureRow {
    assert!(
        (1..=bridge_core::workflow_history::MAX_TERMINAL_ROWS).contains(&index),
        "platform fixture index must stay within the canonical ledger bound"
    );
    let reservation = AttemptReservation {
        identity: bridge_core::ids::AttemptIdentity {
            execution_id: bridge_core::ids::ExecutionId::parse(format!("exec-{index:032x}"))
                .unwrap(),
            attempt_id: bridge_core::ids::AttemptId::parse(format!("attempt-{index:032x}"))
                .unwrap(),
            ordinal: 0,
            parent_attempt_id: None,
        },
        task_id: None,
        workflow: "fixture".into(),
        task_class: "fixture".into(),
        surface: ExecutionSurface::Offline,
        policy: "r2f0a-capacity-fixture".into(),
        workload_fingerprint: "shape-fixture".into(),
        started_ms: 1,
        workload_fingerprint_complete: true,
        prompt_acceptance: "unknown".into(),
        pinned: true,
    };
    let terminal = AttemptTerminal {
        completed_ms: 2,
        work_ms: 1,
        end_to_end_ms: 1,
        queue_ms: 0,
        cancellation_ms: 0,
        cleanup_ms: 0,
        finalization_ms: 0,
        outcome: "completed".into(),
        terminal_reason: "completed".into(),
        producer_terminal: "completed".into(),
        final_message: "nonempty".into(),
        process_liveness: "exited".into(),
        terminal_evidence_capability: "not_applicable".into(),
        terminal_evidence_version: "none".into(),
        terminal_evidence_source: "none".into(),
        terminal_evidence_complete: true,
        terminal_evidence_counts: Default::default(),
        degraded: false,
        prompt_acceptance: "unknown".into(),
        cleanup_disposition: "complete".into(),
        node_counts: NodeCounts {
            completed: 1,
            ..NodeCounts::default()
        },
        policy_trigger_json: None,
        phase_durations: vec![],
        telemetry_complete: true,
        monotonic_clock: true,
    };
    reservation.validate().unwrap();
    terminal.validate().unwrap();
    let reservation_json = serde_json::to_string(&reservation).unwrap();
    let terminal_json = serde_json::to_string(&terminal).unwrap();
    PlatformFixtureRow {
        reservation,
        terminal,
        reservation_json,
        terminal_json,
    }
}

fn insert_platform_fixture_rows(conn: &rusqlite::Connection, rows: u64) {
    assert!(
        (1..=bridge_core::workflow_history::MAX_TERMINAL_ROWS).contains(&rows),
        "platform fixture row count must stay within the canonical ledger bound"
    );
    let transaction = conn.unchecked_transaction().unwrap();
    {
        let mut insert_identity = transaction
            .prepare(
                "INSERT INTO attempt_identities(
                         attempt_id, execution_id, ordinal, task_id, owner_surface,
                         history_disposition)
                     VALUES(?1, ?2, ?3, ?4, ?5, 1)",
            )
            .unwrap();
        let mut insert_summary = transaction
            .prepare(
                "INSERT INTO workflow_attempt_summaries(
                         attempt_id, execution_id, parent_attempt_id, ordinal, task_id,
                         workflow, task_class, surface, policy, workload_fingerprint,
                         workload_fingerprint_complete, started_ms, completed_ms, status,
                         prompt_acceptance, producer_terminal, final_message, process_liveness,
                         terminal_evidence_capability, terminal_evidence_version,
                         terminal_evidence_source, terminal_evidence_complete,
                         telemetry_complete, outcome, degraded, pinned, charged_bytes,
                         reservation_json, terminal_json, terminal_reserve)
                     VALUES(
                         ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                         'terminal', ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23,
                         ?24, ?25, ?26, ?27, ?28, NULL)",
            )
            .unwrap();
        let mut insert_attachment = transaction
            .prepare(
                "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                     VALUES(?1, ?2)",
            )
            .unwrap();
        for index in 1..=rows {
            let row = platform_fixture_row(index);
            let reservation = &row.reservation;
            let terminal = &row.terminal;
            insert_identity
                .execute(rusqlite::params![
                    reservation.identity.attempt_id.as_str(),
                    reservation.identity.execution_id.as_str(),
                    i64::from(reservation.identity.ordinal),
                    reservation.task_id.as_ref().map(|value| value.as_str()),
                    reservation.surface.as_str(),
                ])
                .unwrap();
            insert_summary
                .execute(rusqlite::params![
                    reservation.identity.attempt_id.as_str(),
                    reservation.identity.execution_id.as_str(),
                    reservation
                        .identity
                        .parent_attempt_id
                        .as_ref()
                        .map(|value| value.as_str()),
                    i64::from(reservation.identity.ordinal),
                    reservation.task_id.as_ref().map(|value| value.as_str()),
                    reservation.workflow.as_str(),
                    reservation.task_class.as_str(),
                    reservation.surface.as_str(),
                    reservation.policy.as_str(),
                    reservation.workload_fingerprint.as_str(),
                    reservation.workload_fingerprint_complete,
                    reservation.started_ms,
                    terminal.completed_ms,
                    terminal.prompt_acceptance.as_str(),
                    terminal.producer_terminal.as_str(),
                    terminal.final_message.as_str(),
                    terminal.process_liveness.as_str(),
                    terminal.terminal_evidence_capability.as_str(),
                    terminal.terminal_evidence_version.as_str(),
                    terminal.terminal_evidence_source.as_str(),
                    terminal.terminal_evidence_complete,
                    terminal.telemetry_complete,
                    terminal.outcome.as_str(),
                    terminal.degraded,
                    reservation.pinned,
                    bridge_core::workflow_history::RETAINED_SUMMARY_CHARGE as i64,
                    row.reservation_json,
                    row.terminal_json,
                ])
                .unwrap();
            insert_attachment
                .execute(rusqlite::params![
                    reservation.identity.attempt_id.as_str(),
                    bridge_core::workflow_history::HISTORY_ATTACHMENT_CHARGE as i64,
                ])
                .unwrap();
        }
    }
    transaction.commit().unwrap();
}

struct PlatformFixtureSnapshot {
    summaries: i64,
    attachments: i64,
    identities: i64,
    noncanonical_summaries: i64,
    noncanonical_attachments: i64,
    unstable_identities: i64,
    unstable_fixture_rows: i64,
    allocation: (i64, i64, i64),
}

fn platform_fixture_snapshot(conn: &rusqlite::Connection) -> PlatformFixtureSnapshot {
    PlatformFixtureSnapshot {
        summaries: conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries",
                [],
                |row| row.get(0),
            )
            .unwrap(),
        attachments: conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_history_attachment",
                [],
                |row| row.get(0),
            )
            .unwrap(),
        identities: conn
            .query_row("SELECT COUNT(*) FROM attempt_identities", [], |row| {
                row.get(0)
            })
            .unwrap(),
        noncanonical_summaries: conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries
                     WHERE charged_bytes<>16384",
                [],
                |row| row.get(0),
            )
            .unwrap(),
        noncanonical_attachments: conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_history_attachment
                     WHERE charged_bytes<>1024",
                [],
                |row| row.get(0),
            )
            .unwrap(),
        unstable_identities: conn
            .query_row(
                "SELECT COUNT(*) FROM attempt_identities
                     WHERE ordinal<>0 OR task_id IS NOT NULL OR owner_surface<>'offline'
                        OR history_disposition<>1",
                [],
                |row| row.get(0),
            )
            .unwrap(),
        unstable_fixture_rows: conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries
                     WHERE policy='r2f0a-capacity-fixture'
                       AND (status<>'terminal' OR pinned<>1 OR completed_ms IS NULL
                            OR reservation_json='{}' OR terminal_json IS NULL
                            OR terminal_reserve IS NOT NULL)",
                [],
                |row| row.get(0),
            )
            .unwrap(),
        allocation: conn
            .query_row(
                "SELECT charged_bytes, slots_used, terminal_rows
                     FROM workflow_history_allocation WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap(),
    }
}

async fn assert_platform_fixture_readable(
    store: &SqliteStore,
    pinned_fixture_rows: u64,
    total_completed_rows: u64,
) {
    let completed = store.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(
        completed.len(),
        usize::try_from(total_completed_rows).unwrap()
    );
    for index in [1, pinned_fixture_rows] {
        let expected = platform_fixture_row(index);
        let actual = store
            .attempt(&expected.reservation.identity.attempt_id)
            .await
            .unwrap()
            .expect("representative fixture attempt must remain readable");
        assert_eq!(actual.reservation, expected.reservation);
        assert_eq!(actual.terminal, Some(expected.terminal));
    }
}

fn remove_configured_fixture_locks(path: &std::path::Path) {
    for lock in [
        history_schema_lock_path(path),
        history_kind_lock_path(path),
        history_admission_lock_path(path),
    ] {
        if lock.exists() {
            std::fs::remove_file(lock).unwrap();
        }
    }
}

fn allocation_fixture_snapshot(path: &std::path::Path) -> (Vec<u8>, Vec<std::ffi::OsString>) {
    let mut entries = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    entries.sort();
    (std::fs::read(path).unwrap(), entries)
}

fn canonical_fixture_path(path: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(path.parent().unwrap())
        .unwrap()
        .join(path.file_name().unwrap())
}

fn arm_configured_migration_failpoint(path: &std::path::Path) {
    let mut slot = CONFIGURED_MIGRATION_FAIL_BEFORE_COMMIT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    assert!(slot.is_none(), "a configured migration failpoint leaked");
    *slot = Some(canonical_fixture_path(path));
}

fn configured_migration_failpoint_is_armed(path: &std::path::Path) -> bool {
    CONFIGURED_MIGRATION_FAIL_BEFORE_COMMIT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .as_deref()
        == Some(canonical_fixture_path(path).as_path())
}

fn clear_configured_migration_failpoint() {
    CONFIGURED_MIGRATION_FAIL_BEFORE_COMMIT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .take();
}

fn arm_history_transaction_pause(
    path: &std::path::Path,
    point: HistoryTransactionPausePoint,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let mut slot = HISTORY_TRANSACTION_PAUSE_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    assert!(slot.is_none(), "a history transaction pause hook leaked");
    *slot = Some(HistoryTransactionPauseHook {
        path: canonical_fixture_path(path),
        point,
        reached: reached_tx,
        proceed: proceed_rx,
    });
    (reached_rx, proceed_tx)
}

fn history_transaction_pause_is_armed(
    path: &std::path::Path,
    point: HistoryTransactionPausePoint,
) -> bool {
    HISTORY_TRANSACTION_PAUSE_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|hook| hook.path == canonical_fixture_path(path) && hook.point == point)
}

fn arm_history_admission_contention(path: &std::path::Path) -> std::sync::mpsc::Receiver<()> {
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let mut slot = HISTORY_ADMISSION_CONTENTION_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    assert!(slot.is_none(), "a history contention hook leaked");
    *slot = Some(HistoryAdmissionContentionHook {
        path: canonical_fixture_path(path),
        reached: reached_tx,
    });
    reached_rx
}

fn history_admission_contention_is_armed(path: &std::path::Path) -> bool {
    HISTORY_ADMISSION_CONTENTION_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|hook| hook.path == canonical_fixture_path(path))
}

#[derive(Debug)]
struct LogicalTableSnapshot {
    name: String,
    columns: Vec<String>,
    rows: Vec<Vec<rusqlite::types::Value>>,
}

impl PartialEq for LogicalTableSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.columns == other.columns
            && self.rows.len() == other.rows.len()
            && self.rows.iter().zip(&other.rows).all(|(left, right)| {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| sqlite_value_eq(left, right))
            })
    }
}

#[derive(Debug, PartialEq)]
struct LegacyConfiguredSnapshot {
    schema_version: i64,
    application_id: i64,
    user_version: i64,
    schema: Vec<(String, String, String, String)>,
    tables: Vec<LogicalTableSnapshot>,
}

fn quote_sqlite_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn sqlite_value_eq(left: &rusqlite::types::Value, right: &rusqlite::types::Value) -> bool {
    use rusqlite::types::Value;

    match (left, right) {
        (Value::Real(left), Value::Real(right)) => left.to_bits() == right.to_bits(),
        _ => left == right,
    }
}

fn sqlite_value_cmp(
    left: &rusqlite::types::Value,
    right: &rusqlite::types::Value,
) -> std::cmp::Ordering {
    use rusqlite::types::Value;

    let rank = |value: &Value| match value {
        Value::Null => 0,
        Value::Integer(_) => 1,
        Value::Real(_) => 2,
        Value::Text(_) => 3,
        Value::Blob(_) => 4,
    };
    match (left, right) {
        (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
        (Value::Integer(left), Value::Integer(right)) => left.cmp(right),
        (Value::Real(left), Value::Real(right)) => left.total_cmp(right),
        (Value::Text(left), Value::Text(right)) => left.cmp(right),
        (Value::Blob(left), Value::Blob(right)) => left.cmp(right),
        _ => rank(left).cmp(&rank(right)),
    }
}

fn sqlite_row_cmp(
    left: &[rusqlite::types::Value],
    right: &[rusqlite::types::Value],
) -> std::cmp::Ordering {
    left.iter()
        .zip(right)
        .map(|(left, right)| sqlite_value_cmp(left, right))
        .find(|ordering| *ordering != std::cmp::Ordering::Equal)
        .unwrap_or_else(|| left.len().cmp(&right.len()))
}

fn legacy_configured_snapshot(path: &std::path::Path) -> LegacyConfiguredSnapshot {
    let conn = rusqlite::Connection::open(path).unwrap();
    let pragma = |name: &str| {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .unwrap()
    };
    let schema = {
        let mut statement = conn
            .prepare(
                "SELECT type, name, tbl_name, COALESCE(sql, '')
                     FROM sqlite_master
                     WHERE name NOT GLOB 'sqlite_*'
                     ORDER BY type COLLATE BINARY, name COLLATE BINARY",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let table_names = {
        let mut statement = conn
            .prepare(
                "SELECT name FROM sqlite_master
                     WHERE type='table' AND name NOT GLOB 'sqlite_*'
                     ORDER BY name COLLATE BINARY",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let mut tables = Vec::new();
    for name in table_names {
        let quoted_name = quote_sqlite_identifier(&name);
        let columns = {
            let mut statement = conn
                .prepare(&format!("PRAGMA table_xinfo({quoted_name})"))
                .unwrap();
            let mut columns = statement
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            columns.sort_by_key(|(cid, _)| *cid);
            columns
                .into_iter()
                .map(|(_, column)| column)
                .collect::<Vec<_>>()
        };
        let mut rows = {
            let projection = columns
                .iter()
                .map(|column| quote_sqlite_identifier(column))
                .collect::<Vec<_>>()
                .join(", ");
            let mut statement = conn
                .prepare(&format!("SELECT {projection} FROM {quoted_name}"))
                .unwrap();
            statement
                .query_map([], |row| {
                    (0..columns.len())
                        .map(|index| row.get(index))
                        .collect::<Result<Vec<rusqlite::types::Value>, _>>()
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        rows.sort_by(|left, right| sqlite_row_cmp(left, right));
        tables.push(LogicalTableSnapshot {
            name,
            columns,
            rows,
        });
    }
    LegacyConfiguredSnapshot {
        schema_version: pragma("schema_version"),
        application_id: pragma("application_id"),
        user_version: pragma("user_version"),
        schema,
        tables,
    }
}

fn legacy_configured_fixture_identity(index: u64) -> bridge_core::ids::AttemptIdentity {
    assert_ne!(
        index, 0,
        "configured fixture IDs must not use the forbidden all-zero suffix"
    );
    bridge_core::ids::AttemptIdentity {
        execution_id: bridge_core::ids::ExecutionId::parse(format!("exec-{index:032x}")).unwrap(),
        attempt_id: bridge_core::ids::AttemptId::parse(format!("attempt-{index:032x}")).unwrap(),
        ordinal: 0,
        parent_attempt_id: None,
    }
}

fn legacy_configured_fixture_record(
    index: u64,
    eligible_terminals: bool,
) -> bridge_core::workflow_history::AttemptRecord {
    let pinned = index <= 3 && (!eligible_terminals || index > 2);
    let reservation = AttemptReservation {
        identity: legacy_configured_fixture_identity(index),
        task_id: None,
        workflow: "fixture".into(),
        task_class: "fixture".into(),
        surface: ExecutionSurface::Offline,
        policy: "r2f0a-b3".into(),
        workload_fingerprint: "shape-fixture".into(),
        started_ms: i64::try_from(index).unwrap(),
        workload_fingerprint_complete: true,
        prompt_acceptance: "not_dispatched".into(),
        pinned,
    };
    reservation.validate().unwrap();
    let terminal = if index <= 3 {
        let mut terminal = terminal();
        terminal.completed_ms = i64::try_from(index).unwrap();
        terminal.prompt_acceptance = "not_dispatched".into();
        terminal.validate().unwrap();
        Some(terminal)
    } else {
        None
    };
    bridge_core::workflow_history::AttemptRecord {
        reservation,
        terminal,
    }
}

const LEGACY_REWRITE_RESERVE: &[u8] = b"rewrite-reserve";
const LEGACY_TERMINAL_RESERVE: &[u8] = b"terminal-reserve";
const LEGACY_SQLITE_AUDIT_BLOB: &[u8] = b"\x00sqlite-audit\xff";
const LEGACY_TASK_EXECUTION_ID: &str = "exec-b3a11111111111111111111111111111";
const LEGACY_TASK_ATTEMPT_ID: &str = "attempt-b3a11111111111111111111111111111";
const LEGACY_TASK_ORDINAL: i64 = 7;

fn create_legacy_configured_capacity_fixture(
    path: &std::path::Path,
    eligible_terminals: bool,
    legacy_disposition: bool,
) -> u64 {
    use bridge_core::workflow_history::{
        CONFIGURED_SLOT_CHARGE, MAX_CHARGED_BYTES, MAX_TERMINAL_ROWS,
    };

    drop(SqliteStore::open(path).unwrap());
    let maximum_slots = MAX_TERMINAL_ROWS.min(MAX_CHARGED_BYTES / CONFIGURED_SLOT_CHARGE);
    let rows = maximum_slots + 1;
    let largest_identity = legacy_configured_fixture_identity(rows);
    let first_identity = legacy_configured_fixture_identity(1);
    let orphan_attempt_id =
        bridge_core::ids::AttemptId::parse("attempt-ffffffffffffffffffffffffffffffff").unwrap();
    assert_ne!(orphan_attempt_id, largest_identity.attempt_id);
    let mut conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "WITH RECURSIVE fill(n) AS (
                 VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
             )
             INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface,
                 history_disposition)
             SELECT printf('attempt-%032x', n),
                    printf('exec-%032x', n), 0, NULL, 'offline', ?2
             FROM fill",
        rusqlite::params![
            i64::try_from(rows).unwrap(),
            if legacy_disposition { 0 } else { 1 }
        ],
    )
    .unwrap();
    tx.execute(
            "WITH RECURSIVE fill(n) AS (
                 VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
             )
             INSERT INTO workflow_attempt_summaries(
                 attempt_id, execution_id, ordinal, workflow, task_class, surface,
                 policy, workload_fingerprint, workload_fingerprint_complete, started_ms, completed_ms, status,
                 prompt_acceptance, telemetry_complete, outcome, pinned, charged_bytes,
                 reservation_json, terminal_json, terminal_reserve)
             SELECT printf('attempt-%032x', n),
                    printf('exec-%032x', n), 0, 'fixture', 'fixture',
                    'offline', 'r2f0a-b3', 'shape-fixture', 1, n,
                    CASE WHEN n<=3 THEN n ELSE NULL END,
                    CASE WHEN n<=3 THEN 'terminal' ELSE 'active' END,
                    'not_dispatched', CASE WHEN n<=3 THEN 1 ELSE 0 END,
                    CASE WHEN n<=3 THEN 'completed' ELSE NULL END,
                    CASE
                        WHEN n>3 THEN 0
                        WHEN ?2<>0 AND n<=2 THEN 0
                        ELSE 1
                    END,
                    7, '{}', CASE WHEN n<=3 THEN '{}' ELSE NULL END,
                    CASE WHEN n=4 THEN ?3 ELSE NULL END
             FROM fill",
            rusqlite::params![
                i64::try_from(rows).unwrap(),
                i64::from(eligible_terminals),
                LEGACY_TERMINAL_RESERVE
            ],
        )
        .unwrap();
    {
        let mut update = tx
            .prepare(
                "UPDATE workflow_attempt_summaries
                     SET reservation_json=?2, terminal_json=?3
                     WHERE attempt_id=?1",
            )
            .unwrap();
        for index in 1..=rows {
            let expected = legacy_configured_fixture_record(index, eligible_terminals);
            update
                .execute(rusqlite::params![
                    expected.reservation.identity.attempt_id.as_str(),
                    serde_json::to_string(&expected.reservation).unwrap(),
                    expected
                        .terminal
                        .as_ref()
                        .map(|value| serde_json::to_string(value).unwrap()),
                ])
                .unwrap();
        }
    }
    tx.execute(
        "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
             VALUES(?1, 1024), (?2, 1024)",
        rusqlite::params![
            first_identity.attempt_id.as_str(),
            orphan_attempt_id.as_str()
        ],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO workflow_history_rewrite_reserve(singleton, reserve)
             VALUES(1, ?1)",
        [LEGACY_REWRITE_RESERVE],
    )
    .unwrap();
    tx.execute_batch(
        "CREATE TABLE sqliteAudit(
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 kind TEXT NOT NULL,
                 score REAL NOT NULL,
                 optional_value TEXT,
                 payload BLOB NOT NULL
             );",
    )
    .unwrap();
    tx.execute(
        "INSERT INTO sqliteAudit(kind, score, optional_value, payload)
             VALUES(?1, ?2, NULL, ?3)",
        rusqlite::params!["literal-prefix", 1.25_f64, LEGACY_SQLITE_AUDIT_BLOB],
    )
    .unwrap();
    tx.execute_batch(
        "CREATE TABLE task_attempt_identities(
                 task_id TEXT PRIMARY KEY,
                 attempt_id TEXT NOT NULL,
                 execution_id TEXT NOT NULL,
                 ordinal INTEGER NOT NULL
             );",
    )
    .unwrap();
    tx.execute(
        "INSERT INTO task_attempt_identities(task_id, attempt_id, execution_id, ordinal)
             VALUES(?1, ?2, ?3, ?4)",
        rusqlite::params![
            LEGACY_TASK_EXECUTION_ID,
            LEGACY_TASK_ATTEMPT_ID,
            LEGACY_TASK_EXECUTION_ID,
            LEGACY_TASK_ORDINAL
        ],
    )
    .unwrap();
    tx.execute_batch("PRAGMA application_id=424242; PRAGMA user_version=23;")
        .unwrap();
    tx.commit().unwrap();
    if legacy_disposition {
        conn.execute_batch(
            "ALTER TABLE attempt_identities
                 RENAME COLUMN history_disposition TO summary_attached;",
        )
        .unwrap();
    }
    rows
}

async fn assert_legacy_configured_survivors_readable(
    store: &SqliteStore,
    eligible_terminals: bool,
) {
    use bridge_core::workflow_history::WorkflowHistoryStore as _;

    let collected = legacy_configured_fixture_record(1, eligible_terminals);
    assert!(store
        .attempt(&collected.reservation.identity.attempt_id)
        .await
        .unwrap()
        .is_none());
    for index in [2, 3, 4] {
        let expected = legacy_configured_fixture_record(index, eligible_terminals);
        let actual = store
            .attempt(&expected.reservation.identity.attempt_id)
            .await
            .unwrap()
            .expect("representative migrated survivor must remain production-readable");
        assert_eq!(actual, expected);
        assert_eq!(actual.terminal.is_some(), index <= 3);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unnecessary_cast)]
#[test]
fn canonical_parent_syscall_errors_preserve_typed_precedence() {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    fn assert_reason(error: LedgerError, expected: R) {
        assert_eq!(error.reason, expected);
        assert_eq!(error.sqlite_primary_code, None);
        assert_eq!(error.sqlite_extended_code, None);
    }

    let io = std::io::Error::from_raw_os_error(libc::EIO);
    assert_reason(history_parent_open_error(&io), R::Io);
    assert_reason(history_parent_permission_error(&io, R::Io), R::Io);
    assert_reason(platform_bootstrap_error(&io, false), R::Io);
    for code in [libc::ENOENT, libc::ENOTDIR, libc::ELOOP] {
        let error = std::io::Error::from_raw_os_error(code);
        assert_reason(history_parent_open_error(&error), R::Open);
        assert_reason(platform_bootstrap_error(&error, true), R::Open);
        assert_reason(platform_bootstrap_error(&error, false), R::Io);
    }
    for code in [libc::EACCES, libc::EPERM, libc::EROFS] {
        let error = std::io::Error::from_raw_os_error(code);
        assert_reason(history_parent_open_error(&error), R::ReadOnlyParent);
        assert_reason(platform_bootstrap_error(&error, true), R::ReadOnlyParent);
        assert_reason(platform_bootstrap_error(&error, false), R::ReadOnlyParent);
    }

    let stable = || {
        Ok((
            7,
            9,
            unsafe { libc::geteuid() },
            PLATFORM_DIRECTORY_FILE_TYPE,
            0o700,
        ))
    };
    assert_reason(
        platform_handoff_child_observation_error(
            LedgerError::new(R::ReadOnlyParent),
            stable(),
            (7, 9),
            true,
        ),
        R::ReadOnlyParent,
    );
    assert_reason(
        platform_handoff_child_observation_error(LedgerError::new(R::Open), stable(), (7, 9), true),
        R::Open,
    );
    assert_reason(
        platform_handoff_child_observation_error(LedgerError::new(R::Io), stable(), (7, 9), true),
        R::Io,
    );
    assert_reason(
        platform_handoff_child_observation_error(
            LedgerError::new(R::ReadOnlyParent),
            Ok((
                7,
                9,
                unsafe { libc::geteuid() },
                PLATFORM_DIRECTORY_FILE_TYPE,
                0o000,
            )),
            (7, 9),
            true,
        ),
        R::Open,
    );
    assert_reason(
        platform_handoff_child_observation_error(
            LedgerError::new(R::ReadOnlyParent),
            Err(LedgerError::new(R::Io)),
            (7, 9),
            true,
        ),
        R::Io,
    );
    assert_reason(
        platform_handoff_open_error(
            &std::io::Error::from_raw_os_error(libc::EACCES),
            stable(),
            (7, 9),
            true,
        ),
        R::ReadOnlyParent,
    );
    assert_reason(
        platform_handoff_open_error(&io, stable(), (7, 9), true),
        R::Io,
    );
    for observation in [
        Ok((
            7,
            8,
            unsafe { libc::geteuid() },
            PLATFORM_DIRECTORY_FILE_TYPE,
            0o700,
        )),
        Ok((
            7,
            9,
            unsafe { libc::geteuid() },
            libc::S_IFREG as u32,
            0o700,
        )),
        Ok((
            7,
            9,
            unsafe { libc::geteuid() } + 1,
            PLATFORM_DIRECTORY_FILE_TYPE,
            0o700,
        )),
        Ok((
            7,
            9,
            unsafe { libc::geteuid() },
            PLATFORM_DIRECTORY_FILE_TYPE,
            0o000,
        )),
    ] {
        assert_reason(
            platform_handoff_open_error(&io, observation, (7, 9), true),
            R::Open,
        );
    }
    assert_reason(
        platform_handoff_open_error(&io, Err(LedgerError::new(R::Io)), (7, 9), true),
        R::Io,
    );
    assert_reason(
        platform_handoff_open_error(
            &std::io::Error::from_raw_os_error(libc::EACCES),
            Ok((
                7,
                9,
                unsafe { libc::geteuid() },
                PLATFORM_DIRECTORY_FILE_TYPE,
                0o500,
            )),
            (7, 9),
            false,
        ),
        R::ReadOnlyParent,
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn history_parent_proof_collisions_random_failure_and_cleanup_are_exact() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::fmt::Write as _;
    use std::os::unix::fs::symlink;

    fn proof_name(bytes: [u8; 32]) -> String {
        let mut encoded = String::with_capacity(64);
        for byte in bytes {
            write!(&mut encoded, "{byte:02x}").unwrap();
        }
        format!("{HISTORY_PARENT_PROOF_PREFIX}{encoded}")
    }

    fn arm(
        failpoint: Option<HistoryParentProofFailpoint>,
        random_names: impl IntoIterator<Item = [u8; 32]>,
    ) {
        HISTORY_PARENT_PROOF_TEST_HOOKS.with(|slot| {
            *slot.borrow_mut() = HistoryParentProofTestHooks {
                failpoint,
                random_names: random_names.into_iter().collect(),
            };
        });
    }

    fn proof_entries(directory: &std::path::Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| {
                name.to_string_lossy()
                    .starts_with(HISTORY_PARENT_PROOF_PREFIX)
            })
            .collect()
    }

    let collision_dir = tempfile::tempdir().unwrap();
    let collision_path = collision_dir.path().join("history.sqlite");
    let regular_bytes = [1_u8; 32];
    let symlink_bytes = [2_u8; 32];
    let success_bytes = [3_u8; 32];
    let regular = collision_dir.path().join(proof_name(regular_bytes));
    let alias = collision_dir.path().join(proof_name(symlink_bytes));
    let victim = collision_dir.path().join("victim");
    std::fs::write(&regular, b"collision").unwrap();
    std::fs::write(&victim, b"victim").unwrap();
    symlink(&victim, &alias).unwrap();
    arm(None, [regular_bytes, symlink_bytes, success_bytes]);
    drop(HistoryParent::prove(&collision_path).unwrap());
    assert_eq!(std::fs::read(&regular).unwrap(), b"collision");
    assert_eq!(std::fs::read_link(&alias).unwrap(), victim);
    assert!(!collision_dir
        .path()
        .join(proof_name(success_bytes))
        .exists());

    let exhausted_dir = tempfile::tempdir().unwrap();
    let exhausted_path = exhausted_dir.path().join("history.sqlite");
    let collisions = (16_u8..32).map(|byte| [byte; 32]).collect::<Vec<_>>();
    for bytes in &collisions {
        std::fs::write(exhausted_dir.path().join(proof_name(*bytes)), b"untouched").unwrap();
    }
    arm(None, collisions.iter().copied());
    let error = HistoryParent::prove(&exhausted_path).err().unwrap();
    assert_eq!(error.reason, R::Collision);
    assert_eq!(error.sqlite_primary_code, None);
    assert_eq!(error.sqlite_extended_code, None);
    for bytes in collisions {
        assert_eq!(
            std::fs::read(exhausted_dir.path().join(proof_name(bytes))).unwrap(),
            b"untouched"
        );
    }

    let random_dir = tempfile::tempdir().unwrap();
    arm(Some(HistoryParentProofFailpoint::Random), []);
    let error = HistoryParent::prove(&random_dir.path().join("history.sqlite"))
        .err()
        .unwrap();
    assert_eq!(error.reason, R::Io);
    assert_eq!(error.sqlite_primary_code, None);
    assert_eq!(error.sqlite_extended_code, None);
    assert!(proof_entries(random_dir.path()).is_empty());

    for (index, failpoint) in [
        HistoryParentProofFailpoint::AfterValidatedCreate,
        HistoryParentProofFailpoint::BeforeUnlink,
    ]
    .into_iter()
    .enumerate()
    {
        let fail_dir = tempfile::tempdir().unwrap();
        arm(Some(failpoint), [[64_u8 + index as u8; 32]]);
        let error = HistoryParent::prove(&fail_dir.path().join("history.sqlite"))
            .err()
            .unwrap();
        assert_eq!(error.reason, R::Io);
        assert_eq!(error.sqlite_primary_code, None);
        assert_eq!(error.sqlite_extended_code, None);
        assert!(
            proof_entries(fail_dir.path()).is_empty(),
            "ordinary proof failure left an artifact"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn history_parent_accepts_owned_group_and_other_writable_directory() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().unwrap();
    let parent = directory.path().join("owned-shared-parent");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
    let path = parent.join("history.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    assert_eq!(
        std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
        0o777
    );
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[test]
fn unsupported_target_refuses_all_history_writers_before_mutation() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let selection = PlatformHistorySelection {
        path: directory.path().join("selected/workflow-history.sqlite"),
    };
    let errors = [
        selection.open_concurrent().err().unwrap(),
        selection.open_lifetime().err().unwrap(),
        SqliteStore::open(&path).err().unwrap(),
        SqliteStore::open_shared_history(&path).err().unwrap(),
        SqliteStore::open_platform_history(&path).err().unwrap(),
        SqliteStore::open_history(&path).err().unwrap(),
        SqliteStore::open_history_admin(&path).err().unwrap(),
        SqliteStore::open_configured_history_admin(&path)
            .err()
            .unwrap(),
        SqliteStore::open_platform_history_admin(&path)
            .err()
            .unwrap(),
    ];
    for error in errors {
        assert_eq!(error.reason, R::Open);
        assert_eq!(error.sqlite_primary_code, None);
        assert_eq!(error.sqlite_extended_code, None);
    }
    assert!(std::fs::read_dir(directory.path())
        .unwrap()
        .next()
        .is_none());

    let read_only = SqliteStore::open_history_read_only(&path)
        .err()
        .expect("untagged read-only history keeps its existing typed refusal");
    assert_eq!(read_only.reason, R::Migration);
    assert!(std::fs::read_dir(directory.path())
        .unwrap()
        .next()
        .is_none());
}

fn assert_configured_openers_refuse_unchanged(
    path: &std::path::Path,
    expected: bridge_core::workflow_history::LedgerUnavailableReason,
) {
    remove_configured_fixture_locks(path);
    let before = allocation_fixture_snapshot(path);
    for error in [
        SqliteStore::open(path)
            .err()
            .expect("untyped lifetime open must fully validate the tagged fixture"),
        SqliteStore::open_configured_history_read_only(path)
            .err()
            .expect("configured read-only stats must refuse the fixture"),
        SqliteStore::open_shared_history(path)
            .err()
            .expect("configured lifetime open must refuse the fixture"),
        SqliteStore::open_configured_history_admin(path)
            .err()
            .expect("configured admin open must refuse the fixture"),
    ] {
        assert_eq!(error.reason, expected);
        assert_eq!(error.sqlite_primary_code, None);
        assert_eq!(error.sqlite_extended_code, None);
    }
    assert_eq!(
        allocation_fixture_snapshot(path),
        before,
        "refusal changed database bytes or created a bridge lock/artifact"
    );
}

fn terminal() -> AttemptTerminal {
    AttemptTerminal {
        completed_ms: 2_000,
        work_ms: 700,
        end_to_end_ms: 1_000,
        queue_ms: 100,
        cancellation_ms: 0,
        cleanup_ms: 100,
        finalization_ms: 100,
        outcome: "completed".into(),
        terminal_reason: "completed".into(),
        producer_terminal: "unknown".into(),
        final_message: "unknown".into(),
        process_liveness: "unknown".into(),
        terminal_evidence_capability: "unsupported".into(),
        terminal_evidence_version: "none".into(),
        terminal_evidence_source: "none".into(),
        terminal_evidence_complete: false,
        terminal_evidence_counts: Default::default(),
        degraded: false,
        prompt_acceptance: "unknown".into(),
        cleanup_disposition: "complete".into(),
        node_counts: NodeCounts {
            completed: 2,
            ..NodeCounts::default()
        },
        policy_trigger_json: None,
        phase_durations: vec![],
        telemetry_complete: true,
        monotonic_clock: true,
    }
}

fn followup(parent: &AttemptReservation, attempt_id: &str) -> AttemptReservation {
    let mut row = reservation();
    row.identity = bridge_core::ids::AttemptIdentity {
        execution_id: parent.identity.execution_id.clone(),
        attempt_id: bridge_core::ids::AttemptId::parse(attempt_id).unwrap(),
        ordinal: parent.identity.ordinal + 1,
        parent_attempt_id: Some(parent.identity.attempt_id.clone()),
    };
    row.started_ms = parent.started_ms + 1;
    row
}

fn served_followup(parent: &AttemptReservation, attempt_id: &str) -> AttemptReservation {
    let mut row = followup(parent, attempt_id);
    row.surface = ExecutionSurface::ServedTask;
    row.task_id = Some(
        bridge_core::ids::TaskId::parse(row.identity.execution_id.as_str().to_owned()).unwrap(),
    );
    row
}

async fn served_resume_fixture(
    path: &std::path::Path,
    allocation_kind: HistoryAllocationKind,
) -> (
    SqliteStore,
    AttemptReservation,
    bridge_core::task_store::TaskAttemptLocator,
) {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};

    let store = match allocation_kind {
        HistoryAllocationKind::Configured => SqliteStore::open_shared_history(path).unwrap(),
        HistoryAllocationKind::Platform => SqliteStore::open_platform_history(path).unwrap(),
    };
    let parent = parent_reservation();
    let child = served_followup(&parent, "attempt-55555555555555555555555555555555");
    let task = child.task_id.clone().unwrap();
    let parent_locator = TaskAttemptLocator {
        identity: parent.identity.clone(),
        telemetry_unavailable: None,
    };
    let child_locator = TaskAttemptLocator {
        identity: child.identity.clone(),
        telemetry_unavailable: None,
    };
    store
        .create_with_attempt_locator(&primary_task_record(&task, 1), &parent_locator)
        .await
        .unwrap();
    assert_eq!(
        store
            .claim_resume_attempt_with_locator(&task, 3, 2, &parent_locator, &child_locator)
            .await
            .unwrap(),
        bridge_core::task_store::ResumeClaim::Resumable { attempt: 1 }
    );
    (store, child, child_locator)
}

async fn configured_served_resume_fixture(
    path: &std::path::Path,
) -> (
    SqliteStore,
    AttemptReservation,
    bridge_core::task_store::TaskAttemptLocator,
) {
    served_resume_fixture(path, HistoryAllocationKind::Configured).await
}

#[tokio::test]
async fn pending_terminal_projection_survives_restart_and_stays_hidden_until_evidence() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskRecordStatus, TaskStore};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("shared.sqlite");
    let identity = parent_reservation().identity;
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let locator = TaskAttemptLocator {
        identity: identity.clone(),
        telemetry_unavailable: None,
    };
    let mut summary = reservation();
    summary.identity = identity.clone();
    summary.task_id = Some(task.clone());
    summary.surface = ExecutionSurface::ServedTask;
    let terminal = terminal();
    let operation = bridge_core::ids::OperationId::parse("op-pending-restart").unwrap();

    let store = SqliteStore::open_shared_history(&path).unwrap();
    store
        .create_with_attempt_locator(&primary_task_record(&task, 1), &locator)
        .await
        .unwrap();
    store.reserve(&summary).await.unwrap();
    assert_eq!(
        store
            .terminalize(&identity.attempt_id, &terminal)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );

    // Model a first boot where summary evidence committed but the primary
    // terminal transaction lost a writer race. The next attempt must use the
    // same immutable evidence and receive Replayed, not Collision.
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker
        .execute_batch("PRAGMA busy_timeout=0; BEGIN IMMEDIATE")
        .unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch("PRAGMA busy_timeout=0")
        .unwrap();
    assert!(store
        .set_terminal_sequenced_pending(
            &task,
            &operation,
            TaskRecordStatus::Completed,
            Some("done"),
            None,
            terminal.completed_ms,
            &identity.attempt_id,
            &terminal,
        )
        .await
        .is_err());
    assert!(store
        .pending_terminal_projection(&task)
        .await
        .unwrap()
        .is_none());
    blocker.execute_batch("ROLLBACK").unwrap();
    let terminal_seq = store
        .set_terminal_sequenced_pending(
            &task,
            &operation,
            TaskRecordStatus::Completed,
            Some("done"),
            None,
            terminal.completed_ms,
            &identity.attempt_id,
            &terminal,
        )
        .await
        .unwrap();

    assert!(
        store
            .set_terminal(
                &task,
                TaskRecordStatus::Completed,
                Some("bypass"),
                None,
                terminal.completed_ms,
            )
            .await
            .is_err(),
        "an ordinary terminal writer cannot bypass exact evidence"
    );
    assert!(
        store
            .set_terminal_sequenced(
                &task,
                &operation,
                TaskRecordStatus::Completed,
                Some("bypass"),
                None,
                terminal.completed_ms,
            )
            .await
            .is_err(),
        "a sequenced ordinary writer cannot bypass exact evidence"
    );
    assert_eq!(
        store.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Working,
        "a completed primary row remains private until exact evidence is reconciled"
    );
    assert!(store.journal_from(&task, -1).await.unwrap().is_empty());
    let snapshot = store.progress_snapshot(&task).await.unwrap();
    assert_eq!(snapshot.status, TaskRecordStatus::Working);
    assert_eq!(snapshot.terminal_seq, None);
    assert_eq!(snapshot.cut_seq, terminal_seq - 1);
    drop(store);

    let reopened = SqliteStore::open_shared_history(&path).unwrap();
    let pending = reopened
        .pending_terminal_projection(&task)
        .await
        .unwrap()
        .expect("the exact immutable terminal must survive restart");
    assert_eq!(pending.attempt_id, identity.attempt_id);
    assert_eq!(pending.terminal, terminal);
    assert_eq!(pending.task.status, TaskRecordStatus::Completed);
    assert_eq!(
        reopened.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Working
    );

    let wrong_attempt =
        bridge_core::ids::AttemptId::parse("attempt-ffffffffffffffffffffffffffffffff").unwrap();
    assert!(reopened
        .mark_terminal_projection_ready(&task, &wrong_attempt)
        .await
        .is_err());
    assert_eq!(
        reopened.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Working,
        "an unrelated completion cannot publish the pending row"
    );

    assert_eq!(
        reopened
            .terminalize(&identity.attempt_id, &pending.terminal)
            .await
            .unwrap(),
        TerminalWrite::Replayed
    );
    reopened
        .mark_terminal_projection_ready(&task, &identity.attempt_id)
        .await
        .unwrap();
    assert_eq!(
        reopened.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Completed
    );
    let events = reopened
        .journal_from(&task, terminal_seq - 1)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0].kind,
        bridge_core::orch::OrchEventKind::Terminal { .. }
    ));
}

#[tokio::test]
async fn conflicting_summary_cannot_publish_completed_without_exact_marker() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskRecordStatus, TaskStore};
    use bridge_core::workflow_history::LedgerUnavailableReason;

    let store = SqliteStore::open_in_memory().unwrap();
    let identity = parent_reservation().identity;
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let locator = TaskAttemptLocator {
        identity: identity.clone(),
        telemetry_unavailable: None,
    };
    store
        .create_with_attempt_locator(&primary_task_record(&task, 1), &locator)
        .await
        .unwrap();
    let mut summary = reservation();
    summary.identity = identity.clone();
    summary.task_id = Some(task.clone());
    summary.surface = ExecutionSurface::ServedTask;
    store.reserve(&summary).await.unwrap();

    let mut prior = terminal();
    prior.terminal_reason = "prior_owner".into();
    store
        .terminalize(&identity.attempt_id, &prior)
        .await
        .unwrap();
    let expected = terminal();
    store
        .set_terminal_sequenced_pending(
            &task,
            &bridge_core::ids::OperationId::parse("op-conflicting-summary").unwrap(),
            TaskRecordStatus::Completed,
            Some("done"),
            None,
            expected.completed_ms,
            &identity.attempt_id,
            &expected,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .terminalize(&identity.attempt_id, &expected)
            .await
            .unwrap(),
        TerminalWrite::Conflict
    );
    assert_eq!(
        store.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Working,
        "a conflict alone is not durable evidence for a public completion"
    );
    assert_eq!(
        store
            .get_attempt_locator(&task)
            .await
            .unwrap()
            .unwrap()
            .telemetry_unavailable,
        None
    );

    store
        .mark_attempt_telemetry_unavailable(
            &task,
            &identity.attempt_id,
            LedgerUnavailableReason::Collision,
        )
        .await
        .unwrap();
    store
        .mark_terminal_projection_ready(&task, &identity.attempt_id)
        .await
        .unwrap();
    assert_eq!(
        store.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Completed
    );
}

#[test]
fn tagged_malformed_locator_is_corruption_without_sqlite_codes() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};
    use bridge_core::workflow_history::LedgerUnavailableReason;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("malformed-locator.sqlite");
    let identity = parent_reservation().identity;
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = SqliteStore::open_shared_history(&path).unwrap();
    runtime
        .block_on(store.create_with_attempt_locator(
            &primary_task_record(&task, 1),
            &TaskAttemptLocator {
                identity,
                telemetry_unavailable: None,
            },
        ))
        .unwrap();
    drop(store);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "DROP INDEX idx_tasks_terminal_projection;
                 UPDATE task_attempt_locators SET locator_json='{';",
        )
        .unwrap();
    drop(connection);

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("malformed locator migration must refuse opening");
    assert_eq!(error.reason, LedgerUnavailableReason::Corruption);
    assert_eq!(error.sqlite_primary_code, None);
    assert_eq!(error.sqlite_extended_code, None);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let recreated: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='index' AND name='idx_tasks_terminal_projection'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        recreated, 0,
        "typed validation failure must roll back every earlier migration write"
    );
}

#[test]
fn conflicting_legacy_identity_authority_uses_typed_migration_validation() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};
    use bridge_core::workflow_history::LedgerUnavailableReason;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("conflicting-authority.sqlite");
    let identity = parent_reservation().identity;
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = SqliteStore::open_shared_history(&path).unwrap();
    runtime
        .block_on(store.create_with_attempt_locator(
            &primary_task_record(&task, 1),
            &TaskAttemptLocator {
                identity: identity.clone(),
                telemetry_unavailable: None,
            },
        ))
        .unwrap();
    drop(store);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE task_attempt_identities(
                     task_id TEXT PRIMARY KEY,
                     attempt_id TEXT NOT NULL,
                     execution_id TEXT NOT NULL,
                     ordinal INTEGER NOT NULL
                 );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO task_attempt_identities(task_id, attempt_id, execution_id, ordinal)
                 VALUES(?1, ?2, 'exec-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 0)",
            rusqlite::params![task.as_str(), identity.attempt_id.as_str()],
        )
        .unwrap();
    drop(connection);

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("conflicting legacy authority must refuse opening");
    assert_eq!(error.reason, LedgerUnavailableReason::Migration);
    assert_eq!(error.sqlite_primary_code, None);
    assert_eq!(error.sqlite_extended_code, None);
}

#[test]
fn corrupt_database_remains_distinct_from_typed_migration_validation() {
    use bridge_core::workflow_history::LedgerUnavailableReason;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("corrupt.sqlite");
    std::fs::write(&path, b"not a sqlite database").unwrap();
    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("corrupt database must refuse opening");
    assert_eq!(error.reason, LedgerUnavailableReason::Corruption);
    assert!(error.sqlite_primary_code.is_some());
    assert!(error.sqlite_extended_code.is_some());
}
#[tokio::test]
async fn served_resume_accepts_one_summary_gap_and_rejects_forks() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};

    let store = SqliteStore::open_in_memory().unwrap();
    let parent = parent_reservation();
    let child = served_followup(&parent, "attempt-55555555555555555555555555555555");
    let task = child.task_id.clone().unwrap();
    let parent_locator = TaskAttemptLocator {
        identity: parent.identity.clone(),
        telemetry_unavailable: None,
    };
    let child_locator = TaskAttemptLocator {
        identity: child.identity.clone(),
        telemetry_unavailable: None,
    };
    store
        .create_with_attempt_locator(&primary_task_record(&task, 1), &parent_locator)
        .await
        .unwrap();
    assert_eq!(
        store
            .claim_resume_attempt_with_locator(&task, 3, 2, &parent_locator, &child_locator)
            .await
            .unwrap(),
        bridge_core::task_store::ResumeClaim::Resumable { attempt: 1 }
    );

    store.reserve(&child).await.unwrap();
    let retained_parent: Option<String> = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT parent_attempt_id FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![child.identity.attempt_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        retained_parent.as_deref(),
        Some(parent.identity.attempt_id.as_str()),
        "the legitimate one-summary gap must retain its admitted parent"
    );
    assert_eq!(
        store.get_attempt_locator(&task).await.unwrap(),
        Some(child_locator),
        "successful summary attachment must not rewrite primary lineage"
    );

    let fork = served_followup(&parent, "attempt-66666666666666666666666666666666");
    assert_eq!(
        store.reserve(&fork).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Collision,
        "a missing optional summary cannot be used to fork the durable task lineage"
    );
}

#[tokio::test]
async fn configured_served_reservation_rejects_false_parent_from_primary_locator() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-false-parent.sqlite");
    let (store, child, child_locator) = configured_served_resume_fixture(&path).await;
    let task = child.task_id.clone().unwrap();
    let false_parent =
        bridge_core::ids::AttemptId::parse("attempt-77777777777777777777777777777777").unwrap();
    let mut forged = child.clone();
    forged.identity.parent_attempt_id = Some(false_parent.clone());

    assert_eq!(
        store.reserve(&forged).await.unwrap_err().reason,
        R::Collision,
        "the primary child locator must reject a different absent parent"
    );

    let (child_summaries, false_parent_summaries, disposition) = {
        let conn = store.conn.lock().unwrap();
        let child_summaries: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1",
                rusqlite::params![child.identity.attempt_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let false_parent_summaries: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE parent_attempt_id=?1",
                rusqlite::params![false_parent.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let disposition: (i64, Option<String>) = conn
            .query_row(
                "SELECT history_disposition, history_unavailable_reason
                     FROM attempt_identities WHERE attempt_id=?1",
                rusqlite::params![child.identity.attempt_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        (child_summaries, false_parent_summaries, disposition)
    };
    assert_eq!(child_summaries, 0);
    assert_eq!(false_parent_summaries, 0);
    assert_eq!(disposition, (2, Some(R::Collision.as_str().to_owned())));
    assert_eq!(
        store.get_attempt_locator(&task).await.unwrap(),
        Some(TaskAttemptLocator {
            identity: child_locator.identity,
            telemetry_unavailable: Some(R::Collision),
        }),
        "the refusal marker must preserve the exact admitted parent"
    );
}

#[tokio::test]
async fn colocated_platform_served_reservation_rejects_false_parent_from_primary_locator() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-false-parent.sqlite");
    let (store, child, child_locator) =
        served_resume_fixture(&path, HistoryAllocationKind::Platform).await;
    let task = child.task_id.clone().unwrap();
    let false_parent =
        bridge_core::ids::AttemptId::parse("attempt-77777777777777777777777777777777").unwrap();
    let mut forged = child.clone();
    forged.identity.parent_attempt_id = Some(false_parent.clone());

    assert_eq!(
        store.reserve(&forged).await.unwrap_err().reason,
        R::Collision,
        "the colocated Platform primary locator must reject a different absent parent"
    );

    let (child_summaries, false_parent_summaries, disposition) = {
        let conn = store.conn.lock().unwrap();
        let child_summaries: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1",
                rusqlite::params![child.identity.attempt_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let false_parent_summaries: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE parent_attempt_id=?1",
                rusqlite::params![false_parent.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let disposition: (i64, Option<String>) = conn
            .query_row(
                "SELECT history_disposition, history_unavailable_reason
                     FROM attempt_identities WHERE attempt_id=?1",
                rusqlite::params![child.identity.attempt_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        (child_summaries, false_parent_summaries, disposition)
    };
    assert_eq!(child_summaries, 0);
    assert_eq!(false_parent_summaries, 0);
    assert_eq!(disposition, (2, Some(R::Collision.as_str().to_owned())));
    assert_eq!(
        store.get_attempt_locator(&task).await.unwrap(),
        Some(TaskAttemptLocator {
            identity: child_locator.identity,
            telemetry_unavailable: Some(R::Collision),
        }),
        "the refusal marker must preserve the exact admitted Platform parent"
    );
}

#[tokio::test]
async fn served_reservation_rejects_malformed_or_nontext_primary_locator_as_corruption() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-malformed-locator.sqlite");
    let (store, child, _) = configured_served_resume_fixture(&path).await;
    for (label, value) in [
        (
            "malformed JSON",
            rusqlite::types::Value::Text("{".to_owned()),
        ),
        ("integer", rusqlite::types::Value::Integer(7)),
        ("blob", rusqlite::types::Value::Blob(vec![0xff])),
    ] {
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE task_attempt_locators SET locator_json=?2 WHERE task_id=?1",
                rusqlite::params![child.task_id.as_ref().unwrap().as_str(), value],
            )
            .unwrap();

        assert_eq!(
            store.reserve(&child).await.unwrap_err().reason,
            R::Corruption,
            "{label} must be classified as persisted corruption"
        );
        let summaries: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1",
                rusqlite::params![child.identity.attempt_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(summaries, 0, "{label} must remain atomic");
    }
}

#[tokio::test]
async fn served_reservation_rejects_nonparent_locator_mismatch_as_corruption() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for field in ["attempt", "execution", "ordinal", "telemetry"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .join(format!("configured-{field}-mismatch.sqlite"));
        let (store, child, mut locator) = configured_served_resume_fixture(&path).await;
        match field {
            "attempt" => {
                locator.identity.attempt_id =
                    bridge_core::ids::AttemptId::parse("attempt-88888888888888888888888888888888")
                        .unwrap();
            }
            "execution" => {
                locator.identity.execution_id =
                    bridge_core::ids::ExecutionId::parse("exec-99999999999999999999999999999999")
                        .unwrap();
            }
            "ordinal" => locator.identity.ordinal += 1,
            "telemetry" => locator.telemetry_unavailable = Some(R::Io),
            _ => unreachable!(),
        }
        let locator_json = serde_json::to_string(&locator).unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE task_attempt_locators SET locator_json=?2 WHERE task_id=?1",
                rusqlite::params![child.task_id.as_ref().unwrap().as_str(), locator_json],
            )
            .unwrap();

        assert_eq!(
            store.reserve(&child).await.unwrap_err().reason,
            R::Corruption,
            "{field} disagreement must be a cross-table corruption"
        );
        let summaries: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1",
                rusqlite::params![child.identity.attempt_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(summaries, 0, "{field} corruption must remain atomic");
    }
}

#[tokio::test]
async fn configured_served_reservation_requires_colocated_primary_locator() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-missing-locator.sqlite");
    let (store, child, _) = configured_served_resume_fixture(&path).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM task_attempt_locators WHERE task_id=?1",
            rusqlite::params![child.task_id.as_ref().unwrap().as_str()],
        )
        .unwrap();

    assert_eq!(
        store.reserve(&child).await.unwrap_err().reason,
        R::Corruption
    );
    let state: (i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT history_disposition,
                        (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1)
                 FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![child.identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, (0, 0));
}

#[tokio::test]
async fn colocated_platform_served_reservation_requires_primary_locator() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-missing-locator.sqlite");
    let (store, child, _) = served_resume_fixture(&path, HistoryAllocationKind::Platform).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM task_attempt_locators WHERE task_id=?1",
            rusqlite::params![child.task_id.as_ref().unwrap().as_str()],
        )
        .unwrap();

    assert_eq!(
        store.reserve(&child).await.unwrap_err().reason,
        R::Corruption
    );
    let state: (i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT history_disposition,
                        (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1)
                 FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![child.identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        (0, 0),
        "missing colocated Platform lineage must remain atomic at disposition 0"
    );
}

#[tokio::test]
async fn public_open_retains_configured_locator_requirement() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("public-open-configured.sqlite");
    let (store, child, _) = configured_served_resume_fixture(&path).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM task_attempt_locators WHERE task_id=?1",
            rusqlite::params![child.task_id.as_ref().unwrap().as_str()],
        )
        .unwrap();
    drop(store);

    let store = SqliteStore::open(&path).unwrap();
    let canonical_path = path.canonicalize().unwrap();
    assert_eq!(
        store.history_allocation_kind,
        Some(HistoryAllocationKind::Configured)
    );
    assert_eq!(
        store.history_path.as_deref(),
        Some(canonical_path.as_path())
    );
    let false_parent =
        bridge_core::ids::AttemptId::parse("attempt-77777777777777777777777777777777").unwrap();
    let mut forged = child.clone();
    forged.identity.parent_attempt_id = Some(false_parent);

    assert_eq!(
        store.reserve(&forged).await.unwrap_err().reason,
        R::Corruption,
        "a public reopen must not fail open when configured lineage is missing"
    );
    let state: (i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT history_disposition,
                        (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1)
                 FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![child.identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        (0, 0),
        "missing configured lineage must not persist a forged summary"
    );
}

#[tokio::test]
async fn standalone_platform_served_reservation_without_primary_locator_remains_fail_open() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-no-primary-locator.sqlite");
    let store = SqliteStore::open_platform_history(&path).unwrap();
    let parent = parent_reservation();
    let child = served_followup(&parent, "attempt-55555555555555555555555555555555");
    let task = child.task_id.as_ref().unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO attempt_identities(
                     attempt_id, execution_id, ordinal, task_id,
                     owner_surface, history_disposition)
                 VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                child.identity.attempt_id.as_str(),
                child.identity.execution_id.as_str(),
                i64::from(child.identity.ordinal),
                task.as_str()
            ],
        )
        .unwrap();

    store.reserve(&child).await.unwrap();
    let state: (Option<String>, i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT parent_attempt_id,
                        (SELECT COUNT(*) FROM task_attempt_locators),
                        (SELECT history_disposition FROM attempt_identities
                         WHERE attempt_id=?1)
                 FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![child.identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        (Some(parent.identity.attempt_id.as_str().to_owned()), 0, 1)
    );
}

#[tokio::test]
async fn present_resume_parent_must_be_terminal_and_cannot_fork() {
    let store = SqliteStore::open_in_memory().unwrap();
    let parent = parent_reservation();
    let child = followup(&parent, "attempt-55555555555555555555555555555555");
    store.reserve(&parent).await.unwrap();
    assert_eq!(
        store.reserve(&child).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Collision,
        "provider work cannot resume while its parent is still active"
    );
    store
        .terminalize(&parent.identity.attempt_id, &terminal())
        .await
        .unwrap();
    store.reserve(&child).await.unwrap();

    let fork = followup(&parent, "attempt-66666666666666666666666666666666");
    assert_eq!(
        store.reserve(&fork).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Collision,
        "a terminal parent can have only one direct successor"
    );
}

#[tokio::test]
async fn persisted_prompt_and_terminal_core_evidence_are_sticky() {
    let store = SqliteStore::open_in_memory().unwrap();
    let mut row = reservation();
    row.prompt_acceptance = "unknown".into();
    store.reserve(&row).await.unwrap();
    assert!(store
        .mark_prompt_acceptance(&row.identity.attempt_id, "not_dispatched")
        .await
        .is_err());
    store
        .mark_prompt_acceptance(&row.identity.attempt_id, "dispatch_uncertain")
        .await
        .unwrap();
    let mut value = terminal();
    value.prompt_acceptance = "not_dispatched".into();
    value.producer_terminal = "completed".into();
    value.final_message = "nonempty".into();
    value.process_liveness = "exited".into();
    store
        .terminalize(&row.identity.attempt_id, &value)
        .await
        .unwrap();

    let completed = store.completed_between(0, 3_000).await.unwrap();
    assert_eq!(completed.len(), 1);
    let persisted = &completed[0].terminal;
    assert_eq!(persisted.prompt_acceptance, "dispatch_uncertain");
    assert_eq!(persisted.producer_terminal, "completed");
    assert_eq!(persisted.final_message, "nonempty");
    assert_eq!(persisted.process_liveness, "exited");
    assert_eq!(persisted.terminal_evidence_capability, "unsupported");
    assert!(!persisted.terminal_evidence_complete);
}

#[tokio::test]
async fn activity_tally_and_cleanup_settlement_are_bounded_replay_safe_enrichment() {
    use bridge_core::attempt_activity::{ActivityTally, ATTEMPT_PHASE_COUNT};
    use bridge_core::workflow_history::TerminalWrite;

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    let tally = ActivityTally {
        activity: 3,
        meaningful_progress: 2,
        phase_activity: [1; ATTEMPT_PHASE_COUNT],
        last_elapsed_ms: 9,
        last_progress_elapsed_ms: 8,
        max_advance: 7,
        overflowed: true,
    };
    store
        .record_activity_tally(&row.identity.attempt_id, &tally)
        .await
        .unwrap();
    assert_eq!(
        store
            .activity_tally(&row.identity.attempt_id)
            .await
            .unwrap(),
        Some(tally)
    );

    let mut value = terminal();
    value.cleanup_disposition = "pending".into();
    store
        .terminalize(&row.identity.attempt_id, &value)
        .await
        .unwrap();
    assert_eq!(
        store
            .settle_cleanup(&row.identity.attempt_id, "complete")
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    assert_eq!(
        store
            .settle_cleanup(&row.identity.attempt_id, "complete")
            .await
            .unwrap(),
        TerminalWrite::Replayed
    );
    assert_eq!(
        store
            .settle_cleanup(&row.identity.attempt_id, "failed")
            .await
            .unwrap(),
        TerminalWrite::Conflict
    );
    let mut settled = value.clone();
    settled.cleanup_disposition = "complete".into();
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &settled)
            .await
            .unwrap(),
        TerminalWrite::Replayed
    );
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &value)
            .await
            .unwrap(),
        TerminalWrite::Conflict
    );
}

#[tokio::test]
async fn cleanup_pending_terminal_is_age_protected_until_exact_settlement() {
    use bridge_core::workflow_history::{TerminalWrite, WorkflowHistoryStore, RETENTION_DAYS};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cleanup-pending-age.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let pending = reservation();
    let pending_id = pending.identity.attempt_id.clone();
    store.reserve(&pending).await.unwrap();
    let mut pending_terminal = terminal();
    pending_terminal.cleanup_disposition = "pending".into();
    store
        .terminalize(&pending_id, &pending_terminal)
        .await
        .unwrap();

    let mut replacement = reservation();
    replacement.started_ms = pending_terminal
        .completed_ms
        .saturating_add(RETENTION_DAYS * 24 * 60 * 60 * 1_000)
        .saturating_add(1);
    store.reserve(&replacement).await.unwrap();
    assert!(
        store.attempt(&pending_id).await.unwrap().is_some(),
        "age retention must not delete unsettled cleanup custody"
    );
    let pending_projection: (i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT pinned, cleanup_pending FROM workflow_attempt_summaries
                 WHERE attempt_id=?1",
            rusqlite::params![pending_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(pending_projection, (0, 1));

    assert_eq!(
        store.settle_cleanup(&pending_id, "complete").await.unwrap(),
        TerminalWrite::Applied
    );
    assert_eq!(
        store.settle_cleanup(&pending_id, "complete").await.unwrap(),
        TerminalWrite::Replayed
    );
    assert_eq!(
        store.settle_cleanup(&pending_id, "failed").await.unwrap(),
        TerminalWrite::Conflict
    );
    let settled_projection: (i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT pinned, cleanup_pending FROM workflow_attempt_summaries
                 WHERE attempt_id=?1",
            rusqlite::params![pending_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(settled_projection, (0, 0));

    let mut later = reservation();
    later.started_ms = replacement
        .started_ms
        .saturating_add(RETENTION_DAYS * 24 * 60 * 60 * 1_000)
        .saturating_add(1);
    store.reserve(&later).await.unwrap();
    assert!(
        store.attempt(&pending_id).await.unwrap().is_none(),
        "exact settlement makes the old unpinned row retention-eligible"
    );
}

#[tokio::test]
async fn cleanup_pending_plus_user_pins_returns_capacity_protected() {
    use bridge_core::workflow_history::{
        LedgerUnavailableReason as R, WorkflowHistoryStore, CONFIGURED_SLOT_CHARGE,
        MAX_CHARGED_BYTES,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cleanup-pending-capacity.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let pending = reservation();
    let pending_id = pending.identity.attempt_id.clone();
    store.reserve(&pending).await.unwrap();
    let mut pending_terminal = terminal();
    pending_terminal.cleanup_disposition = "pending".into();
    store
        .terminalize(&pending_id, &pending_terminal)
        .await
        .unwrap();

    let production_slots = MAX_CHARGED_BYTES / CONFIGURED_SLOT_CHARGE;
    let filler_slots = production_slots.saturating_sub(1);
    {
        let mut connection = store.conn.lock().unwrap();
        let transaction = connection.transaction().unwrap();
        transaction
            .execute(
                "WITH RECURSIVE fill(n) AS (
                         VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
                     )
                     INSERT INTO attempt_identities(
                         attempt_id, execution_id, ordinal, owner_surface, history_disposition)
                     SELECT printf('attempt-pinned-%018d', n),
                            printf('exec-pinned-%021d', n), 0, 'offline', 1
                     FROM fill",
                rusqlite::params![i64::try_from(filler_slots).unwrap()],
            )
            .unwrap();
        transaction
            .execute(
                "WITH RECURSIVE fill(n) AS (
                         VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
                     )
                     INSERT INTO workflow_attempt_summaries(
                         attempt_id, execution_id, ordinal, workflow, task_class, surface,
                         policy, workload_fingerprint, started_ms, status, prompt_acceptance,
                         pinned, charged_bytes, reservation_json)
                     SELECT printf('attempt-pinned-%018d', n),
                            printf('exec-pinned-%021d', n), 0, 'fixture', 'fixture',
                            'offline', 'r2f0b', 'shape-fixture', 1, 'active',
                            'not_dispatched', 1, 16384, '{}'
                     FROM fill",
                rusqlite::params![i64::try_from(filler_slots).unwrap()],
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                     SELECT attempt_id, 1024 FROM workflow_attempt_summaries
                     WHERE attempt_id LIKE 'attempt-pinned-%'",
                [],
            )
            .unwrap();
        transaction
            .execute(
                "UPDATE workflow_history_allocation
                     SET charged_bytes=?1, slots_used=?2 WHERE singleton=1",
                rusqlite::params![
                    i64::try_from(production_slots * CONFIGURED_SLOT_CHARGE).unwrap(),
                    i64::try_from(production_slots).unwrap()
                ],
            )
            .unwrap();
        transaction.commit().unwrap();
    }

    let incoming = reservation();
    assert_eq!(
        store.reserve(&incoming).await.unwrap_err().reason,
        R::CapacityProtected,
        "cleanup-pending and user-pinned rows are both capacity-protected"
    );
    let pending_projection: (i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT pinned, cleanup_pending FROM workflow_attempt_summaries
                 WHERE attempt_id=?1",
            rusqlite::params![pending_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(pending_projection, (0, 1));

    store.settle_cleanup(&pending_id, "failed").await.unwrap();
    store
        .reserve(&incoming)
        .await
        .expect("settlement makes exactly the unpinned terminal row reclaimable");
    assert!(store.attempt(&pending_id).await.unwrap().is_none());
}

#[tokio::test]
async fn exact_attempt_reads_reject_corrupt_identity_authority_and_projections() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    let substituted = reservation_with_ids(
        "exec-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "attempt-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    let substituted_json = serde_json::to_string(&substituted).unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET reservation_json=?2
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str(), substituted_json],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "the exact lookup must bind the requested, projected, and JSON identities"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE attempt_identities SET history_disposition=0 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "a detached or inconsistent permanent authority row is corrupt"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET workflow='different'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "an immutable reservation projection must match its JSON snapshot"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .terminalize(&row.identity.attempt_id, &terminal())
        .await
        .unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET outcome='failed'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "terminal projections must match the exact terminal JSON"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET ordinal='not-an-integer'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "a projection value with an incompatible persisted type is corrupt"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET pinned=1 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "the mutable pin projection must match its rewritten reservation JSON"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET status='terminal' WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "terminal status without immutable terminal evidence is corrupt"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .terminalize(&row.identity.attempt_id, &terminal())
        .await
        .unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET status='active' WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "active status with immutable terminal evidence is corrupt"
    );
}

#[tokio::test]
async fn completed_between_missing_projection_is_migration() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let store = SqliteStore::open_in_memory().unwrap();
    assert!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap()
            .is_empty(),
        "an unchanged valid empty range must remain readable"
    );

    let row = reservation();
    let mut value = terminal();
    value.prompt_acceptance = "not_dispatched".into();
    store.reserve(&row).await.unwrap();
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &value)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    let completed = WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
        .await
        .unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].reservation, row);
    assert_eq!(completed[0].terminal, value);

    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET ordinal='not-an-integer'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "an incompatible selected row value must remain corruption"
    );
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET ordinal=?2 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str(), row.identity.ordinal],
        )
        .unwrap();

    store
        .conn
        .lock()
        .unwrap()
        .execute_batch("ALTER TABLE workflow_attempt_summaries DROP COLUMN workflow")
        .unwrap();
    assert_eq!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Migration,
        "a missing immutable summary projection must require migration"
    );
}

#[tokio::test]
async fn completed_between_validates_reservation_projection_and_authority() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    async fn terminalized(
        reservation: &AttemptReservation,
        terminal: &AttemptTerminal,
    ) -> SqliteStore {
        let store = SqliteStore::open_in_memory().unwrap();
        store.reserve(reservation).await.unwrap();
        assert_eq!(
            store
                .terminalize(&reservation.identity.attempt_id, terminal)
                .await
                .unwrap(),
            TerminalWrite::Applied
        );
        store
    }

    fn legacy_terminal() -> AttemptTerminal {
        let mut terminal = terminal();
        terminal.outcome = "failed".into();
        terminal.terminal_reason = "prompt_barrier_failed".into();
        terminal.degraded = true;
        terminal.prompt_acceptance = "unknown".into();
        terminal.telemetry_complete = false;
        terminal
    }

    // The completed-range reader must bind a selected terminal summary to
    // that summary's immutable reservation projections and permanent
    // identity authority. Valid reservation JSON for another attempt must
    // not be paired with the selected attempt's terminal evidence.
    let row_a = reservation_with_ids(
        "exec-70000000000000000000000000000001",
        "attempt-70000000000000000000000000000001",
    );
    let value_a = terminal();
    let store = terminalized(&row_a, &value_a).await;
    let row_b = reservation_with_ids(
        "exec-70000000000000000000000000000002",
        "attempt-70000000000000000000000000000002",
    );
    assert_eq!(row_b.surface, row_a.surface);
    assert_eq!(row_b.prompt_acceptance, row_a.prompt_acceptance);
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET reservation_json=?2
                 WHERE attempt_id=?1",
            rusqlite::params![
                row_a.identity.attempt_id.as_str(),
                serde_json::to_string(&row_b).unwrap()
            ],
        )
        .unwrap();
    assert_eq!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "valid reservation JSON for B cannot inherit A's terminal evidence"
    );

    let row = reservation();
    let mut value = terminal();
    value.prompt_acceptance = "not_dispatched".into();
    let store = terminalized(&row, &value).await;
    let completed = WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
        .await
        .unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].reservation, row);
    assert_eq!(completed[0].terminal, value);

    let row = reservation();
    let store = terminalized(&row, &terminal()).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET workflow='drifted-workflow'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "duplicated immutable summary projections must match reservation JSON"
    );

    let row = reservation();
    let store = terminalized(&row, &terminal()).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "a completed summary without permanent identity authority is corrupt"
    );

    let row = reservation();
    let store = terminalized(&row, &terminal()).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE attempt_identities SET execution_id=?2 WHERE attempt_id=?1",
            rusqlite::params![
                row.identity.attempt_id.as_str(),
                "exec-70000000000000000000000000000003"
            ],
        )
        .unwrap();
    assert_eq!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "present permanent identity authority must match the selected summary"
    );

    let row = reservation();
    let store = terminalized(&row, &terminal()).await;
    assert!(
        WorkflowHistoryStore::completed_between(&store, 0, 1_999)
            .await
            .unwrap()
            .is_empty(),
        "a valid row outside the inclusive interval must remain absent"
    );

    let row = reservation();
    let legacy = legacy_terminal();
    let store = terminalized(&row, &legacy).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET prompt_acceptance='not_dispatched'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    let completed = WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
        .await
        .unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].reservation.prompt_acceptance, "unknown");
    assert_eq!(completed[0].terminal, legacy);

    let mut row = reservation();
    row.prompt_acceptance = "unknown".into();
    let legacy = legacy_terminal();
    let store = terminalized(&row, &legacy).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET prompt_acceptance='not_dispatched'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "the legacy exception requires immutable reservation state not_dispatched"
    );

    let row = reservation();
    let mut near_miss = legacy_terminal();
    near_miss.terminal_reason = "provider_failed".into();
    let store = terminalized(&row, &near_miss).await;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET prompt_acceptance='not_dispatched'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        WorkflowHistoryStore::completed_between(&store, 0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "a near-miss legacy terminal contradiction must remain corruption"
    );
}

#[tokio::test]
async fn exact_attempt_read_accepts_only_legacy_conservative_prompt_projection() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    fn legacy_terminal() -> AttemptTerminal {
        let mut terminal = terminal();
        terminal.outcome = "failed".into();
        terminal.terminal_reason = "prompt_barrier_failed".into();
        terminal.degraded = true;
        terminal.prompt_acceptance = "unknown".into();
        terminal.telemetry_complete = false;
        terminal
    }

    async fn persisted_legacy_shape(
        terminal: &AttemptTerminal,
    ) -> (SqliteStore, AttemptReservation) {
        let store = SqliteStore::open_in_memory().unwrap();
        let row = reservation();
        store.reserve(&row).await.unwrap();
        store
            .terminalize(&row.identity.attempt_id, terminal)
            .await
            .unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE workflow_attempt_summaries SET prompt_acceptance='not_dispatched'
                     WHERE attempt_id=?1",
                rusqlite::params![row.identity.attempt_id.as_str()],
            )
            .unwrap();
        (store, row)
    }

    // Exercise the real direct-attempt state machine and durable writer. The
    // second trigger models the live seed owner, which committed terminal
    // evidence without advancing the projected prompt column.
    let store = std::sync::Arc::new(SqliteStore::open_in_memory().unwrap());
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_seed_prompt_barrier
                 BEFORE UPDATE OF prompt_acceptance ON workflow_attempt_summaries
                 WHEN NEW.prompt_acceptance='dispatch_uncertain'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected seed prompt barrier failure');
                 END;
                 CREATE TRIGGER preserve_seed_prompt_projection
                 AFTER UPDATE OF terminal_json ON workflow_attempt_summaries
                 WHEN OLD.terminal_json IS NULL AND NEW.terminal_json IS NOT NULL
                 BEGIN
                     UPDATE workflow_attempt_summaries
                     SET prompt_acceptance=OLD.prompt_acceptance
                     WHERE attempt_id=NEW.attempt_id;
                 END;",
        )
        .unwrap();
    let row = reservation();
    let mut barrier = DirectAttemptBarrier::admit(store.clone(), row.clone(), "caller_aborted")
        .await
        .unwrap();
    assert!(barrier.mark_prompt_dispatch().await.is_err());
    let (write, barrier_terminal) = barrier
        .finish("interrupted", "caller_aborted", true, "unknown", true)
        .await
        .unwrap();
    assert_eq!(write, TerminalWrite::Applied);
    let persisted: (String, String) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT prompt_acceptance, terminal_json
                 FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(persisted.0, "not_dispatched");
    assert_eq!(
        serde_json::from_str::<AttemptTerminal>(&persisted.1).unwrap(),
        barrier_terminal
    );
    let record = store
        .attempt(&row.identity.attempt_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.reservation.prompt_acceptance, "unknown");
    let exact_terminal = record.terminal.unwrap();
    assert_eq!(exact_terminal.prompt_acceptance, "unknown");
    assert_eq!(exact_terminal.outcome, "interrupted");

    let failed_terminal = legacy_terminal();
    let (store, row) = persisted_legacy_shape(&failed_terminal).await;
    let record = store
        .attempt(&row.identity.attempt_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.reservation.prompt_acceptance, "unknown");
    assert_eq!(record.terminal.unwrap().outcome, "failed");

    for (name, contradiction) in [
        ("wrong_reason", {
            let mut value = legacy_terminal();
            value.terminal_reason = "provider_failed".into();
            value
        }),
        ("wrong_outcome", {
            let mut value = legacy_terminal();
            value.outcome = "completed".into();
            value
        }),
        ("not_degraded", {
            let mut value = legacy_terminal();
            value.degraded = false;
            value
        }),
        ("telemetry_complete", {
            let mut value = legacy_terminal();
            value.telemetry_complete = true;
            value
        }),
    ] {
        let (store, row) = persisted_legacy_shape(&contradiction).await;
        assert_eq!(
            store
                .attempt(&row.identity.attempt_id)
                .await
                .unwrap_err()
                .reason,
            R::Corruption,
            "{name}"
        );
    }

    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries
                 SET prompt_acceptance='unknown' WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "an active projection cannot invent unknown prompt evidence"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let mut row = reservation();
    row.prompt_acceptance = "dispatch_uncertain".into();
    store.reserve(&row).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries
                 SET prompt_acceptance='not_dispatched' WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "an active projection cannot erase immutable dispatch evidence"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let mut row = reservation();
    row.prompt_acceptance = "dispatch_uncertain".into();
    store.reserve(&row).await.unwrap();
    let terminal_contradiction = legacy_terminal();
    store
        .terminalize(&row.identity.attempt_id, &terminal_contradiction)
        .await
        .unwrap();
    let terminal_json = serde_json::to_string(&terminal_contradiction).unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries
                 SET prompt_acceptance='not_dispatched', terminal_json=?2
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str(), terminal_json],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "the legacy exception cannot erase immutable terminal dispatch evidence"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let mut row = reservation();
    row.prompt_acceptance = "unknown".into();
    store.reserve(&row).await.unwrap();
    let mut reverse = terminal();
    reverse.prompt_acceptance = "not_dispatched".into();
    store
        .terminalize(&row.identity.attempt_id, &reverse)
        .await
        .unwrap();
    let reverse_json = serde_json::to_string(&reverse).unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries
                 SET prompt_acceptance='unknown', terminal_json=?2
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str(), reverse_json],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "the compatibility rule is one-way only"
    );
}

#[tokio::test]
async fn active_rows_are_protected_and_charged_during_capacity_admission() {
    let store = SqliteStore::open_in_memory().unwrap();
    let active = child_reservation();
    store.reserve(&active).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET charged_bytes=?2 WHERE attempt_id=?1",
            rusqlite::params![
                active.identity.attempt_id.as_str(),
                bridge_core::workflow_history::MAX_CHARGED_BYTES as i64
            ],
        )
        .unwrap();
    let error = store.reserve(&parent_reservation()).await.unwrap_err();
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected
    );
    let count: i64 = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='active'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "capacity refusal never evicts an active row");
}
#[tokio::test]
async fn proven_reusable_pages_bound_physical_reclamation() {
    use bridge_core::workflow_history::{
        MAX_CHARGED_BYTES, PERMANENT_IDENTITY_CHARGE, RESERVED_ROW_CHARGE, RETENTION_DAYS,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let store = SqliteStore::open_history(&path).unwrap();
    let expired = child_reservation();
    store.reserve(&expired).await.unwrap();
    store
        .terminalize(&expired.identity.attempt_id, &terminal())
        .await
        .unwrap();

    let expired_lock = attempt_lock_path(&path, &expired);
    std::fs::write(&expired_lock, b"legacy-terminal-lock").unwrap();
    let mode: String = store
        .conn
        .lock()
        .unwrap()
        .query_row("PRAGMA journal_mode=MEMORY", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "memory");

    // Keep the standalone allocation below the hard cap but with less than one
    // fresh reservation charge available. Collecting the expired row creates
    // freelist pages that SQLite can prove are reusable by the new reservation.
    let mut journal = path.as_os_str().to_os_string();
    journal.push("-journal");
    let journal = std::path::PathBuf::from(journal);
    let filler = std::fs::File::create(&journal).unwrap();
    let base_bytes = store.live_history_file_bytes();
    let target_bytes = MAX_CHARGED_BYTES - RESERVED_ROW_CHARGE / 2 - PERMANENT_IDENTITY_CHARGE;
    assert!(base_bytes < target_bytes);
    filler.set_len(target_bytes - base_bytes).unwrap();
    assert!(
        store.live_history_file_bytes() + RESERVED_ROW_CHARGE + PERMANENT_IDENTITY_CHARGE
            > MAX_CHARGED_BYTES
    );

    let mut admitted = parent_reservation();
    admitted.started_ms = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    store.reserve(&admitted).await.unwrap();
    assert!(store.live_history_file_bytes() <= MAX_CHARGED_BYTES);
    assert_eq!(
        store.completed_between(0, i64::MAX).await.unwrap().len(),
        0,
        "the expired terminal row is reclaimed before admission"
    );
    let active: i64 = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='active'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active, 1);
    let future_start = admitted.started_ms;
    let mut current = admitted;
    for cycle in 0_u64..32 {
        store
            .terminalize(&current.identity.attempt_id, &terminal())
            .await
            .unwrap();
        assert!(store.live_history_file_bytes() <= MAX_CHARGED_BYTES);

        let execution = format!("exec-{:032x}", 0x100_u64 + cycle);
        let attempt = format!("attempt-{:032x}", 0x200_u64 + cycle);
        let mut next = reservation_with_ids(&execution, &attempt);
        next.started_ms = future_start + i64::try_from(cycle).unwrap() + 1;
        store.reserve(&next).await.unwrap();
        assert!(
            store.live_history_file_bytes() <= MAX_CHARGED_BYTES,
            "cycle {cycle} crossed the physical database-plus-sidecar ceiling"
        );
        current = next;
    }
    let identities: i64 = store
        .conn
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM attempt_identities", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(identities, 34);
    assert_eq!(store.completed_between(0, i64::MAX).await.unwrap().len(), 0);
    let _ = expired_lock;
}

#[tokio::test]
async fn ordinary_readers_reject_payloadless_platform_fixture_rows() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let store = SqliteStore::open_in_memory().unwrap();
    insert_platform_fixture_rows(&store.conn.lock().unwrap(), 1);
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries
                 SET reservation_json='{}', terminal_json=NULL",
            [],
        )
        .unwrap();
    let attempt_id =
        bridge_core::ids::AttemptId::parse("attempt-00000000000000000000000000000001").unwrap();
    assert_eq!(
        store.attempt(&attempt_id).await.unwrap_err().reason,
        R::Corruption
    );
    assert_eq!(
        store
            .completed_between(0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        R::Corruption
    );
}

#[tokio::test]
async fn latest_reservation_for_task_validates_lineage_projection_and_authority() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    fn task_reservation(
        task: &bridge_core::ids::TaskId,
        execution: &str,
        attempt: &str,
        ordinal: u32,
        started_ms: i64,
    ) -> AttemptReservation {
        let mut row = reservation_with_ids(execution, attempt);
        row.task_id = Some(task.clone());
        row.identity.ordinal = ordinal;
        row.started_ms = started_ms;
        row
    }

    let task_a = bridge_core::ids::TaskId::parse("task-lineage-a").unwrap();
    let task_b = bridge_core::ids::TaskId::parse("task-lineage-b").unwrap();

    let store = SqliteStore::open_in_memory().unwrap();
    let row = task_reservation(
        &task_a,
        "exec-10000000000000000000000000000001",
        "attempt-10000000000000000000000000000001",
        0,
        1_000,
    );
    store.reserve(&row).await.unwrap();
    let mut wrong_lineage = row.clone();
    wrong_lineage.task_id = Some(task_b.clone());
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET reservation_json=?2
                 WHERE attempt_id=?1",
            rusqlite::params![
                row.identity.attempt_id.as_str(),
                serde_json::to_string(&wrong_lineage).unwrap()
            ],
        )
        .unwrap();
    assert_eq!(
        store
            .latest_reservation_for_task(&task_a)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "valid JSON for another task cannot replace the selected lineage"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = task_reservation(
        &task_a,
        "exec-20000000000000000000000000000002",
        "attempt-20000000000000000000000000000002",
        0,
        1_000,
    );
    store.reserve(&row).await.unwrap();
    let mut invalid = row.clone();
    invalid.started_ms = 0;
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET reservation_json=?2
                 WHERE attempt_id=?1",
            rusqlite::params![
                row.identity.attempt_id.as_str(),
                serde_json::to_string(&invalid).unwrap()
            ],
        )
        .unwrap();
    assert_eq!(
        store
            .latest_reservation_for_task(&task_a)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "invalid but deserializable reservation fields are corruption"
    );

    let store = SqliteStore::open_in_memory().unwrap();
    let row = task_reservation(
        &task_a,
        "exec-30000000000000000000000000000003",
        "attempt-30000000000000000000000000000003",
        0,
        1_000,
    );
    store.reserve(&row).await.unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET workflow='wrong-projection'
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .latest_reservation_for_task(&task_a)
            .await
            .unwrap_err()
            .reason,
        R::Corruption,
        "duplicated summary projection drift is corruption"
    );

    for missing in [false, true] {
        let store = SqliteStore::open_in_memory().unwrap();
        let row = task_reservation(
            &task_a,
            if missing {
                "exec-40000000000000000000000000000004"
            } else {
                "exec-50000000000000000000000000000005"
            },
            if missing {
                "attempt-40000000000000000000000000000004"
            } else {
                "attempt-50000000000000000000000000000005"
            },
            0,
            1_000,
        );
        store.reserve(&row).await.unwrap();
        if missing {
            store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "DELETE FROM attempt_identities WHERE attempt_id=?1",
                    rusqlite::params![row.identity.attempt_id.as_str()],
                )
                .unwrap();
        } else {
            store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE attempt_identities SET owner_surface='direct_unary'
                         WHERE attempt_id=?1",
                    rusqlite::params![row.identity.attempt_id.as_str()],
                )
                .unwrap();
        }
        assert_eq!(
            store
                .latest_reservation_for_task(&task_a)
                .await
                .unwrap_err()
                .reason,
            R::Corruption,
            "permanent authority {} is corruption",
            if missing { "absence" } else { "mismatch" }
        );
    }

    let store = SqliteStore::open_in_memory().unwrap();
    let older = task_reservation(
        &task_a,
        "exec-60000000000000000000000000000006",
        "attempt-60000000000000000000000000000006",
        0,
        1_000,
    );
    let mut latest = task_reservation(
        &task_a,
        "exec-60000000000000000000000000000006",
        "attempt-70000000000000000000000000000007",
        1,
        3_000,
    );
    latest.identity.parent_attempt_id = Some(older.identity.attempt_id.clone());
    store.reserve(&older).await.unwrap();
    store
        .terminalize(&older.identity.attempt_id, &terminal())
        .await
        .unwrap();
    store.reserve(&latest).await.unwrap();
    assert_eq!(
        store.latest_reservation_for_task(&task_a).await.unwrap(),
        Some(latest),
        "ordinal is the primary newest-lineage ordering key"
    );
    assert_eq!(
        store.latest_reservation_for_task(&task_b).await.unwrap(),
        None,
        "a genuinely absent task remains Ok(None)"
    );
}

#[tokio::test]
async fn concurrent_capacity_admission_allows_only_one_remaining_slot() {
    use bridge_core::workflow_history::{
        MAX_CHARGED_BYTES, PERMANENT_IDENTITY_CHARGE, RESERVED_ROW_CHARGE,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let store_a = SqliteStore::open_history(&path).unwrap();
    let admission_charge = RESERVED_ROW_CHARGE + PERMANENT_IDENTITY_CHARGE;
    let fixture_rows = MAX_CHARGED_BYTES / admission_charge - 1;
    let fixture_charge = fixture_rows * admission_charge;
    assert!(
        fixture_charge + admission_charge <= MAX_CHARGED_BYTES,
        "the canonical fixture must leave one logical admission"
    );
    assert!(
        fixture_charge + 2 * admission_charge > MAX_CHARGED_BYTES,
        "the canonical fixture must not leave two logical admissions"
    );
    insert_platform_fixture_rows(&store_a.conn.lock().unwrap(), fixture_rows);

    let store_b = SqliteStore::open_history(&path).unwrap();
    let snapshot = platform_fixture_snapshot(&store_b.conn.lock().unwrap());
    let fixture_rows_i64 = i64::try_from(fixture_rows).unwrap();
    assert_eq!(
        (
            snapshot.summaries,
            snapshot.attachments,
            snapshot.identities
        ),
        (fixture_rows_i64, fixture_rows_i64, fixture_rows_i64)
    );
    assert_eq!(snapshot.noncanonical_summaries, 0);
    assert_eq!(snapshot.noncanonical_attachments, 0);
    assert_eq!(snapshot.unstable_identities, 0);
    assert_eq!(snapshot.unstable_fixture_rows, 0);
    assert_eq!(snapshot.allocation, (0, 0, 0));
    assert_platform_fixture_readable(&store_b, fixture_rows, fixture_rows).await;

    let mut first = reservation_with_ids(
        "exec-77777777777777777777777777777777",
        "attempt-88888888888888888888888888888888",
    );
    first.started_ms = 2_000;
    let mut second = reservation_with_ids(
        "exec-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "attempt-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    second.started_ms = 2_000;
    let first_attempt_id = first.identity.attempt_id.clone();
    let second_attempt_id = second.identity.attempt_id.clone();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let spawn = |store: SqliteStore, row: AttemptReservation| {
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            barrier.wait();
            runtime
                .block_on(store.reserve(&row))
                .map_err(|error| error.reason)
        })
    };

    let first = spawn(store_a, first);
    let second = spawn(store_b, second);
    barrier.wait();
    let results = [first.join().unwrap(), second.join().unwrap()];
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| {
                matches!(
                    result,
                    Err(bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected)
                )
            })
            .count(),
        1
    );
    let winning_attempt_id = match (&results[0], &results[1]) {
        (
            Ok(()),
            Err(bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected),
        ) => first_attempt_id.clone(),
        (
            Err(bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected),
            Ok(()),
        ) => second_attempt_id.clone(),
        _ => unreachable!("the asserted result pair has exactly one successful reservation"),
    };
    let inspected = SqliteStore::open_history(&path).unwrap();
    let snapshot = platform_fixture_snapshot(&inspected.conn.lock().unwrap());
    let expected_rows = fixture_rows_i64 + 1;
    assert_eq!(
        (
            snapshot.summaries,
            snapshot.attachments,
            snapshot.identities
        ),
        (expected_rows, expected_rows, expected_rows)
    );
    assert_eq!(snapshot.noncanonical_summaries, 0);
    assert_eq!(snapshot.noncanonical_attachments, 0);
    assert_eq!(snapshot.unstable_identities, 0);
    assert_eq!(snapshot.unstable_fixture_rows, 0);
    assert_eq!(snapshot.allocation, (0, 0, 0));
    assert!(
        inspected.live_history_file_bytes() <= MAX_CHARGED_BYTES,
        "serialized concurrent admission must preserve the physical cap"
    );
    let first_record = inspected.attempt(&first_attempt_id).await.unwrap();
    let second_record = inspected.attempt(&second_attempt_id).await.unwrap();
    assert_eq!(
        usize::from(first_record.is_some()) + usize::from(second_record.is_some()),
        1,
        "exactly one raced reservation must be readable"
    );
    let (winning_record, losing_record) = if winning_attempt_id == first_attempt_id {
        (first_record, second_record)
    } else {
        (second_record, first_record)
    };
    assert!(
        losing_record.is_none(),
        "the capacity-protected raced reservation must remain absent"
    );
    let winner = winning_record.expect("the identified winning reservation must be readable");
    let terminal = winner
        .terminal
        .expect("dead-owner reconciliation must terminalize the winning reservation");
    assert_eq!(terminal.outcome, "interrupted");
    assert_eq!(terminal.terminal_reason, "process_restart");
    assert_eq!(terminal.process_liveness, "exited");
    assert!(terminal.degraded);
    assert_platform_fixture_readable(&inspected, fixture_rows, fixture_rows + 1).await;
}

#[tokio::test]
async fn sqlite_atomic_primary_admission_rejects_completed_cross_execution_attempt_reuse() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};

    let store = SqliteStore::open_in_memory().unwrap();
    let first_identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let first_task = bridge_core::ids::TaskId::parse(first_identity.execution_id.as_str()).unwrap();
    let first_locator = TaskAttemptLocator {
        identity: first_identity.clone(),
        telemetry_unavailable: None,
    };
    store
        .create_with_attempt_locator(&primary_task_record(&first_task, 1), &first_locator)
        .await
        .unwrap();
    store
        .set_terminal(
            &first_task,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            2,
        )
        .await
        .unwrap();

    let mut colliding_identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let colliding_task =
        bridge_core::ids::TaskId::parse(colliding_identity.execution_id.as_str()).unwrap();
    colliding_identity.attempt_id = first_identity.attempt_id;
    let colliding_locator = TaskAttemptLocator {
        identity: colliding_identity,
        telemetry_unavailable: None,
    };
    assert!(store
        .create_with_attempt_locator(&primary_task_record(&colliding_task, 3), &colliding_locator,)
        .await
        .is_err());
    assert_eq!(store.get(&colliding_task).await.unwrap(), None);
    assert_eq!(
        store.get_attempt_locator(&colliding_task).await.unwrap(),
        None,
        "the transaction must roll back both the task and locator"
    );
    assert_eq!(
        store.get_attempt_locator(&first_task).await.unwrap(),
        Some(first_locator)
    );
}
#[tokio::test]
async fn task_and_history_surfaces_share_one_attempt_identity_authority() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};

    let store = SqliteStore::open_in_memory().unwrap();
    let shared_attempt =
        bridge_core::ids::AttemptId::parse("attempt-cccccccccccccccccccccccccccccccc").unwrap();
    let direct_identity = bridge_core::ids::AttemptIdentity {
        execution_id: bridge_core::ids::ExecutionId::parse("exec-dddddddddddddddddddddddddddddddd")
            .unwrap(),
        attempt_id: shared_attempt.clone(),
        ordinal: 0,
        parent_attempt_id: None,
    };
    let mut direct = reservation_with_ids(
        direct_identity.execution_id.as_str(),
        direct_identity.attempt_id.as_str(),
    );
    direct.surface = ExecutionSurface::DirectUnary;
    direct.task_id =
        Some(bridge_core::ids::TaskId::parse(direct_identity.execution_id.as_str()).unwrap());
    store.reserve(&direct).await.unwrap();

    let colliding_identity = bridge_core::ids::AttemptIdentity {
        execution_id: bridge_core::ids::ExecutionId::parse("exec-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
            .unwrap(),
        attempt_id: shared_attempt,
        ordinal: 0,
        parent_attempt_id: None,
    };
    let colliding_task =
        bridge_core::ids::TaskId::parse(colliding_identity.execution_id.as_str()).unwrap();
    let colliding_locator = TaskAttemptLocator {
        identity: colliding_identity,
        telemetry_unavailable: None,
    };
    assert!(store
        .create_with_attempt_locator(&primary_task_record(&colliding_task, 2), &colliding_locator,)
        .await
        .is_err());
    assert_eq!(store.get(&colliding_task).await.unwrap(), None);

    let task_identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(task_identity.execution_id.as_str()).unwrap();
    let locator = TaskAttemptLocator {
        identity: task_identity.clone(),
        telemetry_unavailable: None,
    };
    store
        .create_with_attempt_locator(&primary_task_record(&task, 3), &locator)
        .await
        .unwrap();

    let other_execution =
        bridge_core::ids::ExecutionId::parse("exec-ffffffffffffffffffffffffffffffff").unwrap();
    let colliding_history =
        reservation_with_ids(other_execution.as_str(), task_identity.attempt_id.as_str());
    assert_eq!(
        store.reserve(&colliding_history).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Collision
    );

    let mut exact_served = reservation_with_ids(
        task_identity.execution_id.as_str(),
        task_identity.attempt_id.as_str(),
    );
    exact_served.surface = ExecutionSurface::ServedTask;
    exact_served.task_id = Some(task.clone());
    store.reserve(&exact_served).await.unwrap();
    assert_eq!(
        store.get_attempt_locator(&task).await.unwrap(),
        Some(locator)
    );
}

#[tokio::test]
async fn sqlite_resume_locator_cas_is_atomic_and_attempt_scoped() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskRecord, TaskRecordStatus, TaskStore};

    let store = SqliteStore::open_in_memory().unwrap();
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    store
        .create(&TaskRecord {
            id: task.clone(),
            workflow: "review".into(),
            status: TaskRecordStatus::Working,
            result: None,
            error: None,
            created_ms: 1,
            updated_ms: 1,
            last_artifact_ms: None,
            input: String::new(),
            workflow_spec_json: None,
            resume_attempts: 0,
            session_cwd: None,
            batch_id: None,
            item_id: None,
            artifacts_purged_at: None,
        })
        .await
        .unwrap();
    let first = TaskAttemptLocator {
        identity: identity.clone(),
        telemetry_unavailable: None,
    };
    let next = TaskAttemptLocator {
        identity: identity.resume().unwrap(),
        telemetry_unavailable: None,
    };
    store.put_attempt_locator(&task, &first).await.unwrap();
    assert!(store.put_attempt_locator(&task, &first).await.is_err());

    let mut forged = next.clone();
    forged.identity.ordinal += 1;
    assert!(store
        .claim_resume_attempt_with_locator(&task, 3, 2, &first, &forged)
        .await
        .is_err());
    assert_eq!(
        store.get_attempt_locator(&task).await.unwrap(),
        Some(first.clone())
    );
    assert_eq!(
        store
            .claim_resume_attempt_with_locator(&task, 3, 2, &first, &next)
            .await
            .unwrap(),
        bridge_core::task_store::ResumeClaim::Resumable { attempt: 1 }
    );
    assert!(store
        .mark_attempt_telemetry_unavailable(
            &task,
            &first.identity.attempt_id,
            bridge_core::workflow_history::LedgerUnavailableReason::Io,
        )
        .await
        .is_err());
    assert_eq!(store.get_attempt_locator(&task).await.unwrap(), Some(next));
}

#[tokio::test]
async fn reserve_collision_and_terminal_replay_are_not_prompt_replay() {
    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    assert_eq!(
        store.reserve(&row).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Collision
    );
    let value = terminal();
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &value)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &value)
            .await
            .unwrap(),
        TerminalWrite::Replayed
    );
    let mut conflict = value;
    conflict.work_ms += 1;
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &conflict)
            .await
            .unwrap(),
        TerminalWrite::Conflict
    );
}

#[tokio::test]
async fn legacy_direct_timing_projection_preserves_raw_bytes_and_replay_authority() {
    let store = SqliteStore::open_in_memory().unwrap();
    let mut row = reservation();
    row.surface = ExecutionSurface::DirectUnary;
    row.task_id =
        Some(bridge_core::ids::TaskId::parse(row.identity.execution_id.as_str()).unwrap());
    store.reserve(&row).await.unwrap();

    let mut legacy = terminal();
    legacy.work_ms = legacy.end_to_end_ms;
    legacy.queue_ms = 0;
    legacy.cancellation_ms = 0;
    legacy.cleanup_ms = 0;
    legacy.finalization_ms = 0;
    legacy.phase_durations = vec![bridge_core::workflow_history::PhaseDuration {
        phase: "work".into(),
        duration_ms: legacy.work_ms,
    }];
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &legacy)
            .await
            .unwrap(),
        TerminalWrite::Applied
    );

    let raw_before: String = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT terminal_json FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
            |sqlite_row| sqlite_row.get(0),
        )
        .unwrap();

    let exact = store
        .attempt(&row.identity.attempt_id)
        .await
        .unwrap()
        .unwrap()
        .terminal
        .unwrap();
    assert_eq!(exact.end_to_end_ms, legacy.end_to_end_ms);
    assert_eq!(exact.work_ms, 0);
    assert!(exact.phase_durations.is_empty());
    assert!(!exact.telemetry_complete);

    let completed = store.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].terminal, exact);
    let report = bridge_core::workflow_history::report(0, i64::MAX, &completed);
    assert_eq!(report.excluded["telemetry_incomplete"], 1);

    let raw_after: String = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT terminal_json FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
            |sqlite_row| sqlite_row.get(0),
        )
        .unwrap();
    assert_eq!(raw_after.as_bytes(), raw_before.as_bytes());
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &legacy)
            .await
            .unwrap(),
        TerminalWrite::Replayed
    );
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET telemetry_complete=0 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap_err()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption
    );
    assert_eq!(
        store
            .completed_between(0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
        "completed recovery must validate raw projections before compatibility projection"
    );
    store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE workflow_attempt_summaries SET telemetry_complete='invalid' WHERE attempt_id=?1",
                rusqlite::params![row.identity.attempt_id.as_str()],
            )
            .unwrap();
    assert_eq!(
        store
            .completed_between(0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
        "invalid persisted projection types are row corruption, not transient I/O"
    );
}

#[tokio::test]
async fn completed_range_recovery_preserves_prompt_monotonicity() {
    let store = SqliteStore::open_in_memory().unwrap();
    let mut row = reservation();
    row.prompt_acceptance = "dispatch_uncertain".into();
    store.reserve(&row).await.unwrap();

    let mut value = terminal();
    value.prompt_acceptance = "dispatch_uncertain".into();
    store
        .terminalize(&row.identity.attempt_id, &value)
        .await
        .unwrap();

    let completed = store.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(
        completed[0].reservation.prompt_acceptance,
        "dispatch_uncertain"
    );
    assert_eq!(
        completed[0].terminal.prompt_acceptance,
        "dispatch_uncertain"
    );

    let mut downgraded = value;
    downgraded.prompt_acceptance = "not_dispatched".into();
    let downgraded_json = serde_json::to_string(&downgraded).unwrap();
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries
                 SET prompt_acceptance='not_dispatched', terminal_json=?2
                 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str(), downgraded_json],
        )
        .unwrap();
    assert_eq!(
        store
            .completed_between(0, i64::MAX)
            .await
            .unwrap_err()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
        "range recovery must not erase immutable dispatch-uncertain evidence"
    );
}

#[tokio::test]
async fn live_admin_pin_unpin_is_durable_idempotent_and_attempt_scoped() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured.sqlite");
    let canonical_path = canonical_fixture_path(&path);
    let primary = SqliteStore::open_shared_history(&path).unwrap();
    let row = reservation();
    primary.reserve(&row).await.unwrap();
    primary
        .terminalize(&row.identity.attempt_id, &terminal())
        .await
        .unwrap();

    let admin = SqliteStore::open_history_admin(&path).unwrap();
    assert_eq!(
        admin.history_path.as_deref(),
        Some(canonical_path.as_path())
    );
    assert!(admin.live_history_file_bytes() <= bridge_core::workflow_history::MAX_CHARGED_BYTES);
    assert!(admin
        .set_pinned(&row.identity.attempt_id, true)
        .await
        .unwrap());
    assert!(!admin
        .set_pinned(&row.identity.attempt_id, true)
        .await
        .unwrap());
    let completed = primary.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(completed.len(), 1);
    assert!(completed[0].reservation.pinned);

    assert!(admin
        .set_pinned(&row.identity.attempt_id, false)
        .await
        .unwrap());
    assert!(
        !primary.completed_between(0, i64::MAX).await.unwrap()[0]
            .reservation
            .pinned
    );

    let missing =
        bridge_core::ids::AttemptId::parse("attempt-99999999999999999999999999999999").unwrap();
    assert_eq!(
        admin.set_pinned(&missing, true).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Schema
    );
    primary
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET pinned=1 WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
        )
        .unwrap();
    assert_eq!(
        admin
            .set_pinned(&row.identity.attempt_id, false)
            .await
            .unwrap_err()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption
    );
}

#[tokio::test]
async fn pinned_terminal_survives_age_collection_until_explicitly_unpinned() {
    use bridge_core::workflow_history::RETENTION_DAYS;

    let store = SqliteStore::open_in_memory().unwrap();
    let old = child_reservation();
    store.reserve(&old).await.unwrap();
    store
        .terminalize(&old.identity.attempt_id, &terminal())
        .await
        .unwrap();
    store
        .set_pinned(&old.identity.attempt_id, true)
        .await
        .unwrap();

    let future_start = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    let mut protected_admission = parent_reservation();
    protected_admission.started_ms = future_start;
    store.reserve(&protected_admission).await.unwrap();
    assert!(store
        .completed_between(0, i64::MAX)
        .await
        .unwrap()
        .iter()
        .any(|row| row.reservation.identity.attempt_id == old.identity.attempt_id));

    store
        .set_pinned(&old.identity.attempt_id, false)
        .await
        .unwrap();
    let mut collection = reservation_with_ids(
        "exec-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "attempt-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    collection.started_ms = future_start + 1;
    store.reserve(&collection).await.unwrap();
    assert!(store
        .completed_between(0, i64::MAX)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn boot_interrupts_active_rows_and_completed_query_is_bounded() {
    let store = SqliteStore::open_in_memory().unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .mark_prompt_acceptance(&row.identity.attempt_id, "dispatch_uncertain")
        .await
        .unwrap();
    assert_eq!(store.interrupt_active(3_000).await.unwrap(), 1);
    assert_eq!(store.interrupt_active(4_000).await.unwrap(), 0);
    let rows = store.completed_between(0, 3_000).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].terminal.outcome, "interrupted");
    assert_eq!(
        rows[0].terminal.prompt_acceptance, "dispatch_uncertain",
        "boot interruption preserves the sticky pre-dispatch evidence"
    );
}

#[tokio::test]
async fn terminal_marker_scan_excludes_only_the_exact_active_summary_on_every_boot() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskRecordStatus, TaskStore};

    let store = SqliteStore::open_in_memory().unwrap();
    let mut marked = parent_reservation();
    let task = bridge_core::ids::TaskId::parse(marked.identity.execution_id.as_str()).unwrap();
    marked.task_id = Some(task.clone());
    marked.surface = ExecutionSurface::ServedTask;
    let locator = TaskAttemptLocator {
        identity: marked.identity.clone(),
        telemetry_unavailable: None,
    };
    store
        .create_with_attempt_locator(&primary_task_record(&task, 1_000), &locator)
        .await
        .unwrap();
    store.reserve(&marked).await.unwrap();
    store
        .mark_attempt_telemetry_unavailable(
            &task,
            &marked.identity.attempt_id,
            bridge_core::workflow_history::LedgerUnavailableReason::Io,
        )
        .await
        .unwrap();
    assert!(
        store
            .terminal_attempts_with_telemetry_markers()
            .await
            .unwrap()
            .is_empty(),
        "a marker on a Working primary cannot suppress restart interruption"
    );
    store
        .set_terminal(
            &task,
            TaskRecordStatus::Completed,
            Some("done"),
            None,
            2_000,
        )
        .await
        .unwrap();

    let excluded = store
        .terminal_attempts_with_telemetry_markers()
        .await
        .unwrap();
    assert_eq!(excluded, vec![marked.identity.attempt_id.clone()]);

    let unrelated = child_reservation();
    store.reserve(&unrelated).await.unwrap();
    assert_eq!(
        store
            .interrupt_active_excluding(3_000, &excluded)
            .await
            .unwrap(),
        1,
        "unrelated active attempts remain conservatively interrupted"
    );
    assert!(store
        .attempt(&marked.identity.attempt_id)
        .await
        .unwrap()
        .unwrap()
        .terminal
        .is_none());
    assert_eq!(
        store
            .attempt(&unrelated.identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .unwrap()
            .terminal_reason,
        "process_restart"
    );
    assert_eq!(
        store
            .interrupt_active_excluding(4_000, &excluded)
            .await
            .unwrap(),
        0,
        "the marker-only attempt stays unmodified on later boots"
    );
}

#[tokio::test]
async fn platform_connections_reserve_concurrently_and_reconcile_only_dead_owners() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let store_a = SqliteStore::open_history(&path).unwrap();
    let store_b = SqliteStore::open_history(&path).unwrap();
    let row_a = child_reservation();
    let row_b = parent_reservation();

    store_a.reserve(&row_a).await.unwrap();
    store_b.reserve(&row_b).await.unwrap();
    assert_eq!(
        store_b.interrupt_active(1_500).await.unwrap(),
        0,
        "both process leases are live"
    );

    drop(store_a);
    assert_eq!(
        store_b.interrupt_active(1_600).await.unwrap(),
        1,
        "only the row whose owner disappeared is interrupted"
    );
    assert_eq!(
        store_b
            .terminalize(&row_b.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    let completed = store_b.completed_between(0, 2_000).await.unwrap();
    assert_eq!(completed.len(), 2);
    assert_eq!(
        completed
            .iter()
            .filter(|row| row.terminal.outcome == "interrupted")
            .count(),
        1
    );
}

#[tokio::test]
async fn platform_primary_enforces_physical_cap_without_eager_reconciliation() {
    use bridge_core::workflow_history::MAX_CHARGED_BYTES;
    let assert_transaction_budget = |store: &SqliteStore| {
        let conn = store.conn.lock().unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        let max_pages: i64 = conn
            .query_row("PRAGMA max_page_count", [], |row| row.get(0))
            .unwrap();
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        drop(conn);
        let page_size = u64::try_from(page_size).unwrap();
        let max_pages = u64::try_from(max_pages).unwrap();
        assert!(
            max_pages.saturating_mul(page_size)
                <= MAX_CHARGED_BYTES - HISTORY_SIDECAR_HEADROOM_BYTES
        );
        assert!(
            store
                .live_history_file_bytes()
                .saturating_add(HISTORY_DISK_TRANSACTION_HEADROOM_BYTES)
                <= MAX_CHARGED_BYTES
        );
        assert!(matches!(
            journal_mode.as_str(),
            "delete" | "truncate" | "persist"
        ));
        assert!(store.acquire_history_admission_lease().unwrap().is_some());
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-primary.sqlite");
    let canonical_path = canonical_fixture_path(&path);
    let store = SqliteStore::open_platform_history(&path).unwrap();
    assert_eq!(
        store.history_path.as_deref(),
        Some(canonical_path.as_path())
    );
    assert!(store._lock.is_some());
    assert_transaction_budget(&store);

    let row = reservation();
    store.reserve(&row).await.unwrap();
    assert!(store.live_history_file_bytes() <= MAX_CHARGED_BYTES);
    drop(store);

    let reopened = SqliteStore::open_platform_history(&path).unwrap();
    assert!(
        reopened
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .is_none(),
        "platform construction must leave checkpoint-first reconciliation to the coordinator"
    );
    assert!(reopened.live_history_file_bytes() <= MAX_CHARGED_BYTES);
}

#[tokio::test]
async fn configured_history_ignores_large_unrelated_primary_bytes() {
    use bridge_core::workflow_history::MAX_CHARGED_BYTES;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("large-configured.sqlite");
    let primary = SqliteStore::open(&path).unwrap();
    {
        let conn = primary.conn.lock().unwrap();
        conn.execute_batch(
            "CREATE TABLE unrelated_primary_payload(payload BLOB NOT NULL);
                 INSERT INTO unrelated_primary_payload(payload) VALUES(zeroblob(62914560));
                 PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
        let unrelated_bytes: i64 = conn
            .query_row(
                "SELECT length(payload) FROM unrelated_primary_payload",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unrelated_bytes, 60 * 1024 * 1024);
    }
    drop(primary);
    assert!(
        std::fs::metadata(&path).unwrap().len()
            > MAX_CHARGED_BYTES - HISTORY_SIDECAR_HEADROOM_BYTES,
        "the control must exceed the platform main-file budget"
    );

    let configured = SqliteStore::open_shared_history(&path)
        .expect("configured admission is charged only for retained workflow history");
    let row = reservation();
    configured.reserve(&row).await.unwrap();
    assert_eq!(
        configured
            .terminalize(&row.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
}

#[test]
fn configured_and_platform_openers_persist_distinct_allocation_kinds() {
    fn allocation_kind(path: &std::path::Path) -> String {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        conn.query_row(
            "SELECT allocation_kind FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    let directory = tempfile::tempdir().unwrap();
    let configured_path = directory.path().join("configured.sqlite");
    drop(SqliteStore::open_shared_history(&configured_path).unwrap());
    assert_eq!(allocation_kind(&configured_path), "configured");
    let mismatch = SqliteStore::open_platform_history(&configured_path)
        .err()
        .expect("a platform opener must refuse configured allocation metadata");
    assert_eq!(
        mismatch.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Migration
    );
    assert_eq!(allocation_kind(&configured_path), "configured");

    let platform_path = directory.path().join("platform.sqlite");
    drop(SqliteStore::open_platform_history(&platform_path).unwrap());
    assert_eq!(allocation_kind(&platform_path), "platform");
    let mismatch = SqliteStore::open_shared_history(&platform_path)
        .err()
        .expect("a configured opener must refuse platform allocation metadata");
    assert_eq!(
        mismatch.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Migration
    );
    assert_eq!(allocation_kind(&platform_path), "platform");
}

#[test]
fn only_platform_context_resumes_platform_migrating_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-migrating.sqlite");
    drop(SqliteStore::open_platform_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE workflow_history_allocation SET allocation_state='migrating'
             WHERE singleton=1",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(
        SqliteStore::open_shared_history(&path)
            .err()
            .unwrap()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Migration
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let state: String = conn
        .query_row(
            "SELECT allocation_state FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "migrating", "wrong-kind open must not mutate");
    drop(conn);

    drop(SqliteStore::open_platform_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let state: String = conn
        .query_row(
            "SELECT allocation_state FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "ready");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn platform_migrating_wal_corruption_precedes_availability_and_untyped_open_refuses() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("platform-migrating-precedence.sqlite");
    drop(SqliteStore::open_platform_history(&path).unwrap());
    let canonical = canonical_fixture_path(&path);
    let writer = rusqlite::Connection::open(&canonical).unwrap();
    let mode: String = writer
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    writer
        .execute_batch("PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer
        .execute(
            "UPDATE workflow_history_allocation SET allocation_state='migrating'
                 WHERE singleton=1",
            [],
        )
        .unwrap();
    let allocation_before: (String, String, i64, i64, i64) = writer
        .query_row(
            "SELECT allocation_kind, allocation_state, charged_bytes, slots_used, terminal_rows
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
        .unwrap();
    let journal_before: String = writer
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_before, "wal");

    let valid_before = refusal_state_snapshot(&canonical, &[directory.path()]);
    for error in [
        SqliteStore::open(&canonical).err().unwrap(),
        SqliteStore::open_shared_history(&canonical).err().unwrap(),
        SqliteStore::open_history_read_only(&canonical)
            .err()
            .unwrap(),
        SqliteStore::open_history_admin(&canonical).err().unwrap(),
    ] {
        assert_plain_error(error, R::Migration);
    }
    assert_sqlite_inspection_effects_only(&valid_before, &canonical, &[directory.path()]);
    let allocation_after: (String, String, i64, i64, i64) = writer
        .query_row(
            "SELECT allocation_kind, allocation_state, charged_bytes, slots_used, terminal_rows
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
        .unwrap();
    let journal_after: String = writer
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(allocation_after, allocation_before);
    assert_eq!(journal_after, journal_before);
    let reader = rusqlite::Connection::open(&canonical).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let pinned_charge: i64 = reader
        .query_row(
            "SELECT charged_bytes FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pinned_charge, 0);
    writer
        .execute_batch("PRAGMA ignore_check_constraints=ON;")
        .unwrap();
    writer
        .execute(
            "UPDATE workflow_history_allocation SET charged_bytes=1 WHERE singleton=1",
            [],
        )
        .unwrap();
    let stale_main = directory.path().join("platform-stale-main.sqlite");
    std::fs::copy(&canonical, &stale_main).unwrap();
    let stale_charge: i64 = rusqlite::Connection::open(&stale_main)
        .unwrap()
        .query_row(
            "SELECT charged_bytes FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stale_charge, 0,
        "the invalid platform counter must exist only in live WAL"
    );

    let corrupt_before = refusal_state_snapshot(&canonical, &[directory.path()]);
    for error in [
        SqliteStore::open(&canonical).err().unwrap(),
        SqliteStore::open_shared_history(&canonical).err().unwrap(),
        SqliteStore::open_configured_history_read_only(&canonical)
            .err()
            .unwrap(),
        SqliteStore::open_configured_history_admin(&canonical)
            .err()
            .unwrap(),
    ] {
        assert_plain_error(error, R::Corruption);
    }
    assert_sqlite_inspection_effects_only(&corrupt_before, &canonical, &[directory.path()]);

    writer
        .execute(
            "UPDATE workflow_history_allocation SET charged_bytes=0 WHERE singleton=1",
            [],
        )
        .unwrap();
    reader.execute_batch("ROLLBACK").unwrap();
    drop(reader);
    drop(writer);
    drop(
        SqliteStore::open_platform_history(&canonical)
            .expect("the valid platform context resumes a noncorrupt migrating allocation"),
    );
    let connection = rusqlite::Connection::open(&canonical).unwrap();
    let state: String = connection
        .query_row(
            "SELECT allocation_state FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "ready");
}

#[tokio::test]
async fn committed_reservation_does_not_report_deferred_checkpoint_as_failure() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("post-commit.sqlite");
    let store = SqliteStore::open_history(&path).unwrap();

    let mode: String = {
        let conn = store.conn.lock().unwrap();
        conn.execute_batch("PRAGMA busy_timeout=0").unwrap();
        conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(mode, "wal");

    let reader = rusqlite::Connection::open(&path).unwrap();
    reader
        .execute_batch("PRAGMA busy_timeout=0; BEGIN")
        .unwrap();
    let visible: i64 = reader
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(visible, 0);

    let row = parent_reservation();
    store
        .reserve(&row)
        .await
        .expect("a durable commit must not be reported as a checkpoint failure");
    assert!(
        store
            .attempt(&row.identity.attempt_id)
            .await
            .unwrap()
            .is_some(),
        "the reservation committed before the reader blocked WAL truncation"
    );

    reader.execute_batch("ROLLBACK").unwrap();
    store.checkpoint_and_verify_history_size().unwrap();
}

#[tokio::test]
async fn writable_history_open_reconciles_dead_owners_and_preserves_live_owners() {
    let directory = tempfile::tempdir().unwrap();
    let platform_path = directory.path().join("platform.sqlite");
    let live_store = SqliteStore::open_history(&platform_path).unwrap();
    let live = child_reservation();
    live_store.reserve(&live).await.unwrap();
    let live_lock = attempt_lock_path(&platform_path, &live);
    assert!(live_lock.exists());

    let peer = SqliteStore::open_history(&platform_path).unwrap();
    assert!(peer
        .completed_between(0, i64::MAX)
        .await
        .unwrap()
        .is_empty());
    drop(peer);
    drop(live_store);

    let recovered = SqliteStore::open_history(&platform_path).unwrap();
    assert!(
        !live_lock.exists(),
        "boot reconciliation removes the dead owner's exact attempt lock"
    );
    let rows = recovered.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].terminal.outcome, "interrupted");
    assert_eq!(
        rows[0].terminal.terminal_reason, "process_restart",
        "a new standalone process reconciles a dead owner before admission"
    );

    let configured_path = directory.path().join("configured.sqlite");
    let configured = SqliteStore::open_shared_history(&configured_path).unwrap();
    let configured_row = reservation();
    configured.reserve(&configured_row).await.unwrap();
    drop(configured);

    let configured = SqliteStore::open_shared_history(&configured_path).unwrap();
    assert!(
        configured
            .attempt(&configured_row.identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .is_none(),
        "opening a shared primary cannot interrupt before task checkpoint reconciliation"
    );
    configured.interrupt_active(3_000).await.unwrap();
    let rows = configured.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].terminal.outcome, "interrupted");
}

#[test]
fn startup_reconciliation_failure_is_bounded_and_fails_opening() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    {
        let store = SqliteStore::open_history(&path).unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO workflow_attempt_summaries(
                    attempt_id, execution_id, ordinal, workflow, task_class, surface,
                    policy, workload_fingerprint, started_ms, status, charged_bytes,
                    reservation_json)
                 VALUES('corrupt-attempt','exec-11111111111111111111111111111111',0,
                    'review','workflow','offline','r2f0a','shape-a',1,'active',1,'{}')",
            [],
        )
        .unwrap();
    }

    let error = SqliteStore::open_history(&path)
        .err()
        .expect("corrupt active row must fail opening");
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption
    );
}

#[test]
fn platform_history_process_helper() {
    let Some(path) = std::env::var_os("A2A_BRIDGE_TEST_HISTORY_PATH") else {
        return;
    };
    let ready = std::path::PathBuf::from(
        std::env::var_os("A2A_BRIDGE_TEST_HISTORY_READY").expect("ready path"),
    );
    let release = std::path::PathBuf::from(
        std::env::var_os("A2A_BRIDGE_TEST_HISTORY_RELEASE").expect("release path"),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = SqliteStore::open_history(std::path::Path::new(&path)).unwrap();
    let row = child_reservation();
    runtime.block_on(store.reserve(&row)).unwrap();
    std::fs::write(&ready, b"reserved").unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !release.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "parent did not release child helper"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    runtime
        .block_on(store.terminalize(&row.identity.attempt_id, &terminal()))
        .unwrap();
}

#[test]
fn independent_processes_share_platform_history_without_false_lock_refusal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let ready = directory.path().join("child.ready");
    let release = directory.path().join("child.release");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("sqlite::r2f0a_history_tests::platform_history_process_helper")
        .arg("--exact")
        .arg("--nocapture")
        .env("A2A_BRIDGE_TEST_HISTORY_PATH", &path)
        .env("A2A_BRIDGE_TEST_HISTORY_READY", &ready)
        .env("A2A_BRIDGE_TEST_HISTORY_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let ready_result = loop {
        if ready.exists() {
            break Ok(());
        }
        if let Some(status) = child.try_wait().unwrap() {
            break Err(format!("child exited before reservation: {status}"));
        }
        if std::time::Instant::now() >= deadline {
            break Err("child reservation timed out".to_owned());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let parent_result = ready_result.and_then(|()| {
        let store = SqliteStore::open_history(&path)
            .map_err(|error| format!("parent open failed: {error:?}"))?;
        let row = parent_reservation();
        runtime
            .block_on(store.reserve(&row))
            .map_err(|error| format!("parent reservation failed: {error:?}"))?;
        let interrupted = runtime
            .block_on(store.interrupt_active(1_500))
            .map_err(|error| format!("reconciliation failed: {error:?}"))?;
        if interrupted != 0 {
            return Err(format!(
                "reconciliation interrupted {interrupted} live attempts"
            ));
        }
        runtime
            .block_on(store.terminalize(&row.identity.attempt_id, &terminal()))
            .map_err(|error| format!("parent terminalization failed: {error:?}"))?;
        Ok(store)
    });

    std::fs::write(&release, b"release").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "child failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let store = parent_result.unwrap_or_else(|error| panic!("{error}"));
    let completed = runtime.block_on(store.completed_between(0, 2_000)).unwrap();
    assert_eq!(completed.len(), 2);
    assert!(completed
        .iter()
        .all(|row| row.terminal.outcome == "completed"));
}

#[test]
fn configured_primary_history_keeps_its_exclusive_database_lock() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured.sqlite");
    let _primary = SqliteStore::open_shared_history(&path).unwrap();
    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("second configured primary must be refused");
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Locked
    );
}

#[test]
fn platform_schema_lock_contention_is_bounded_and_fail_closed() {
    use fs2::FileExt;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let schema_lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(history_schema_lock_path(&path))
        .unwrap();
    schema_lock.try_lock_exclusive().unwrap();
    let error =
        SqliteStore::open_history_with_schema_lock_timeout(&path, std::time::Duration::ZERO)
            .err()
            .expect("held schema lock must refuse open");
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Locked
    );
}

#[tokio::test]
async fn sqlite_writer_contention_maps_to_locked_and_releases_failed_reservation_lease() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let blocker = SqliteStore::open_history(&path).unwrap();
    let contender = SqliteStore::open_history(&path).unwrap();
    blocker
        .conn
        .lock()
        .unwrap()
        .execute_batch("BEGIN IMMEDIATE")
        .unwrap();
    contender
        .conn
        .lock()
        .unwrap()
        .execute_batch("PRAGMA busy_timeout = 0")
        .unwrap();

    let row = parent_reservation();
    let error = contender.reserve(&row).await.unwrap_err();
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Locked
    );
    assert!(
        !attempt_lock_path(&path, &row).exists(),
        "a refused reservation removes its newly acquired attempt lock"
    );
    blocker
        .conn
        .lock()
        .unwrap()
        .execute_batch("ROLLBACK")
        .unwrap();
    contender.reserve(&row).await.unwrap();
    contender
        .terminalize(&row.identity.attempt_id, &terminal())
        .await
        .unwrap();
}

#[tokio::test]
async fn near_boundary_terminal_expansion_stays_bounded_for_pinned_lifecycle() {
    use bridge_core::workflow_history::{MAX_CHARGED_BYTES, MAX_PHASES, MAX_TERMINAL_JSON_BYTES};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let store = SqliteStore::open_history(&path).unwrap();
    assert!(store.live_history_file_bytes() <= MAX_CHARGED_BYTES);

    let mut row = parent_reservation();
    row.pinned = true;
    store.reserve(&row).await.unwrap();
    assert!(
        store.live_history_file_bytes() <= MAX_CHARGED_BYTES,
        "reservation must keep the main database plus live WAL/journal/SHM under the hard cap"
    );
    let mode: String = store
        .conn
        .lock()
        .unwrap()
        .query_row("PRAGMA journal_mode=MEMORY", [], |record| record.get(0))
        .unwrap();
    assert_eq!(mode, "memory");
    let mut journal = path.as_os_str().to_os_string();
    journal.push("-journal");
    let journal = std::path::PathBuf::from(journal);
    let filler = std::fs::File::create(&journal).unwrap();
    let base_bytes = store.live_history_file_bytes();
    assert!(base_bytes < MAX_CHARGED_BYTES);
    filler.set_len(MAX_CHARGED_BYTES - base_bytes).unwrap();
    assert_eq!(store.live_history_file_bytes(), MAX_CHARGED_BYTES);

    let mut expanded = terminal();
    expanded.terminal_reason = "x".repeat(bridge_core::workflow_history::MAX_DIMENSION_LEN);
    expanded.phase_durations = (0..MAX_PHASES)
        .map(|_| bridge_core::workflow_history::PhaseDuration {
            phase: "p".repeat(bridge_core::workflow_history::MAX_DIMENSION_LEN),
            duration_ms: 1,
        })
        .collect();
    let encoded = serde_json::to_vec(&expanded).unwrap();
    assert!(encoded.len() <= MAX_TERMINAL_JSON_BYTES);
    store
        .terminalize(&row.identity.attempt_id, &expanded)
        .await
        .unwrap();
    let terminal_bytes = store.live_history_file_bytes();
    assert!(
            terminal_bytes <= MAX_CHARGED_BYTES,
            "terminal expansion of a protected row must remain inside its reservation: observed {terminal_bytes} bytes against {MAX_CHARGED_BYTES}"
        );
    assert!(store
        .completed_between(0, i64::MAX)
        .await
        .unwrap()
        .into_iter()
        .all(|completed| completed.reservation.pinned));
}

#[test]
fn sqlite_failure_classifier_preserves_primary_and_extended_codes() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let extended_io = rusqlite::ffi::SQLITE_IOERR | (1 << 8);
    for (code, reason) in [
        (rusqlite::ffi::SQLITE_BUSY, R::Locked),
        (rusqlite::ffi::SQLITE_READONLY, R::ReadOnlyDatabase),
        (rusqlite::ffi::SQLITE_PERM, R::Permission),
        (rusqlite::ffi::SQLITE_SCHEMA, R::Migration),
        (rusqlite::ffi::SQLITE_CORRUPT, R::Corruption),
        (rusqlite::ffi::SQLITE_CANTOPEN, R::Open),
        (rusqlite::ffi::SQLITE_PROTOCOL, R::AdvisoryLockUnsupported),
        (extended_io, R::Io),
    ] {
        let error = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            Some("bounded test error".into()),
        );
        let classified = history_error(&error);
        assert_eq!(classified.reason, reason, "SQLite code {code}");
        assert_eq!(classified.sqlite_primary_code, Some(code & 0xff));
        assert_eq!(classified.sqlite_extended_code, Some(code));
    }
}

#[test]
fn migration_classifier_preserves_non_schema_sqlite_codes() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let extended_io = rusqlite::ffi::SQLITE_IOERR | (7 << 8);
    for (code, reason) in [
        (extended_io, R::Io),
        (rusqlite::ffi::SQLITE_CANTOPEN, R::Open),
        (rusqlite::ffi::SQLITE_READONLY, R::ReadOnlyDatabase),
        (rusqlite::ffi::SQLITE_CORRUPT, R::Corruption),
    ] {
        let error = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            Some("bounded migration test error".into()),
        );
        let classified = history_migration_error(&error);
        assert_eq!(classified.reason, reason, "SQLite code {code}");
        assert_eq!(classified.sqlite_primary_code, Some(code & 0xff));
        assert_eq!(classified.sqlite_extended_code, Some(code));
    }

    let schema_error = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some("bounded schema test error".into()),
    );
    let classified = history_migration_error(&schema_error);
    assert_eq!(classified.reason, R::Migration);
    assert_eq!(
        classified.sqlite_primary_code,
        Some(rusqlite::ffi::SQLITE_ERROR)
    );
    assert_eq!(
        classified.sqlite_extended_code,
        Some(rusqlite::ffi::SQLITE_ERROR)
    );

    let directory = tempfile::tempdir().unwrap();
    let incompatible_path = directory.path().join("admin-incompatible-schema.sqlite");
    let connection = rusqlite::Connection::open(&incompatible_path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE workflow_attempt_summaries (
                     attempt_id TEXT PRIMARY KEY
                 );",
        )
        .unwrap();
    drop(connection);
    let readonly_error = SqliteStore::open_history_read_only(&incompatible_path)
        .err()
        .expect("a read-only allocation with missing columns must be rejected");
    assert_eq!(readonly_error.reason, R::Migration);
    assert_eq!(readonly_error.sqlite_primary_code, None);
    assert_eq!(readonly_error.sqlite_extended_code, None);

    let admin_error = SqliteStore::open_history_admin(&incompatible_path)
        .err()
        .expect("an admin allocation with missing columns must be rejected");
    assert_eq!(admin_error.reason, R::Migration);
    assert_eq!(admin_error.sqlite_primary_code, None);
    assert_eq!(admin_error.sqlite_extended_code, None);
}

#[test]
fn migration_open_refuses_unknown_schema_before_writable_ddl() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("migration.sqlite");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE VIEW workflow_attempt_summaries AS
                 SELECT 'attempt-placeholder' AS attempt_id;",
        )
        .unwrap();
    drop(connection);

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("the conflicting schema must fail migration");
    assert_eq!(error.reason, R::Corruption);
    assert_eq!(error.sqlite_primary_code, None);
    assert_eq!(error.sqlite_extended_code, None);
}

#[test]
fn readonly_and_admin_schema_probes_preserve_typed_migration_codes() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("admin-missing-schema.sqlite");
    drop(rusqlite::Connection::open(&path).unwrap());
    let readonly_error = SqliteStore::open_history_read_only(&path)
        .err()
        .expect("a read-only allocation without the history schema must be rejected");
    assert_eq!(readonly_error.reason, R::Migration);
    assert_eq!(readonly_error.sqlite_primary_code, None);
    assert_eq!(readonly_error.sqlite_extended_code, None);

    let error = SqliteStore::open_history_admin(&path)
        .err()
        .expect("an allocation without the history schema must be rejected");
    assert_eq!(error.reason, R::Migration);
    assert_eq!(error.sqlite_primary_code, None);
    assert_eq!(error.sqlite_extended_code, None);
}

#[test]
fn filesystem_lock_failures_keep_distinct_typed_categories() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for (kind, reason) in [
        (std::io::ErrorKind::WouldBlock, R::Locked),
        (std::io::ErrorKind::Unsupported, R::AdvisoryLockUnsupported),
        (std::io::ErrorKind::PermissionDenied, R::ReadOnlyLock),
        (std::io::ErrorKind::Other, R::AdvisoryLockIo),
    ] {
        let error = std::io::Error::from(kind);
        assert_eq!(history_lock_error(&error).reason, reason);
    }

    let permission = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    for reason in [R::ReadOnlyDatabase, R::ReadOnlyLock, R::ReadOnlyParent] {
        assert_eq!(
            history_io_error_with_permission(&permission, R::Io, reason).reason,
            reason
        );
    }
}

#[cfg(unix)]
#[test]
fn readonly_history_open_process_helper() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::MetadataExt as _;

    fn existing_parent(path: &std::path::Path) -> &std::path::Path {
        let mut parent = path.parent().unwrap();
        while !parent.exists() {
            parent = parent.parent().unwrap();
        }
        parent
    }

    fn snapshot(path: &std::path::Path) -> Vec<(std::path::PathBuf, bool, u64, Option<Vec<u8>>)> {
        fn visit(
            root: &std::path::Path,
            directory: &std::path::Path,
            entries: &mut Vec<(std::path::PathBuf, bool, u64, Option<Vec<u8>>)>,
        ) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let entry = entry.unwrap();
                let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
                let relative = entry.path().strip_prefix(root).unwrap().to_path_buf();
                let bytes = if metadata.is_file()
                    && !entry.file_name().to_string_lossy().ends_with("-shm")
                {
                    Some(std::fs::read(entry.path()).unwrap())
                } else {
                    None
                };
                entries.push((relative, metadata.is_dir(), metadata.len(), bytes));
                if metadata.is_dir() {
                    visit(root, &entry.path(), entries);
                }
            }
        }

        let root = existing_parent(path);
        let mut entries = Vec::new();
        visit(root, root, &mut entries);
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    let Some(path) = std::env::var_os("A2A_BRIDGE_TEST_READONLY_PATH") else {
        return;
    };
    let path = std::path::Path::new(&path);
    if std::env::var_os("A2A_BRIDGE_TEST_DROPPED_IDS").is_some() {
        assert_eq!(unsafe { libc::geteuid() }, 65_534);
        assert_eq!(unsafe { libc::getegid() }, 65_534);
        assert_eq!(
            std::fs::metadata(existing_parent(path)).unwrap().uid(),
            65_534
        );
    }
    if let Some(expected_uid) = std::env::var_os("A2A_BRIDGE_TEST_PARENT_UID") {
        let expected_uid = expected_uid.to_string_lossy().parse::<u32>().unwrap();
        assert_eq!(unsafe { libc::geteuid() }, 65_534);
        assert_eq!(unsafe { libc::getegid() }, 65_534);
        assert_eq!(
            std::fs::metadata(existing_parent(path)).unwrap().uid(),
            expected_uid
        );
    }
    let before = snapshot(path);
    let expected = match std::env::var("A2A_BRIDGE_TEST_READONLY_EXPECT")
        .unwrap()
        .as_str()
    {
        "parent" => R::ReadOnlyParent,
        "lock" => R::ReadOnlyLock,
        "database" => R::ReadOnlyDatabase,
        other => panic!("unknown read-only fixture kind: {other}"),
    };
    let opener = std::env::var("A2A_BRIDGE_TEST_READONLY_OPEN").unwrap_or_else(|_| "shared".into());
    let result = match opener.as_str() {
        "untyped" => SqliteStore::open(path),
        "shared" => SqliteStore::open_shared_history(path),
        "configured" => SqliteStore::open_shared_history(path),
        "platform" => SqliteStore::open_platform_history(path),
        "concurrent" => SqliteStore::open_history(path),
        "admin" => SqliteStore::open_history_admin(path),
        "configured-admin" => SqliteStore::open_configured_history_admin(path),
        "platform-admin" => SqliteStore::open_platform_history_admin(path),
        "configured-stats" => SqliteStore::open_configured_history_read_only(path),
        other => panic!("unknown read-only fixture opener: {other}"),
    };
    if opener == "configured-stats" {
        drop(result.expect("configured read-only stats must remain usable"));
    } else {
        let error = result.err().expect("read-only fixture must refuse opening");
        assert_eq!(error.reason, expected);
    }
    assert_eq!(snapshot(path), before);
    assert!(std::fs::read_dir(existing_parent(path))
        .unwrap()
        .all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(HISTORY_PARENT_PROOF_PREFIX)
        }));
}

#[cfg(unix)]
#[test]
fn real_readonly_parent_lock_and_database_failures_remain_distinct() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::process::CommandExt;

    fn chown_tree(path: &std::path::Path, uid: u32, gid: u32) {
        use std::os::unix::ffi::OsStrExt as _;

        if path.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                chown_tree(&entry.unwrap().path(), uid, gid);
            }
        }
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(path.as_ptr(), uid, gid) }, 0);
    }

    fn existing_parent(path: &std::path::Path) -> &std::path::Path {
        let mut parent = path.parent().unwrap();
        while !parent.exists() {
            parent = parent.parent().unwrap();
        }
        parent
    }

    fn set_mode(path: &std::path::Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn run_fixture(
        executable: &std::path::Path,
        path: &std::path::Path,
        expected: &str,
        opener: &str,
        drop_privileges: bool,
    ) {
        let mut command = std::process::Command::new(executable);
        command
            .arg("sqlite::r2f0a_history_tests::readonly_history_open_process_helper")
            .arg("--exact")
            .arg("--nocapture")
            .env("A2A_BRIDGE_TEST_READONLY_PATH", path)
            .env("A2A_BRIDGE_TEST_READONLY_EXPECT", expected)
            .env("A2A_BRIDGE_TEST_READONLY_OPEN", opener)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if drop_privileges {
            chown_tree(existing_parent(path), 65_534, 65_534);
            command
                .uid(65_534)
                .gid(65_534)
                .env("A2A_BRIDGE_TEST_DROPPED_IDS", "1");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{expected} fixture failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let directory = tempfile::tempdir().unwrap();
    set_mode(directory.path(), 0o755);
    let drop_privileges = std::fs::metadata(directory.path()).unwrap().uid() == 0;
    let current_exe = std::env::current_exe().unwrap();
    let test_executable = if drop_privileges {
        // GitHub's workspace ancestry is not guaranteed to be searchable by the
        // dropped UID. Re-execute the same test binary from the deliberately
        // world-searchable fixture root so this test measures store permissions.
        let helper = directory.path().join("bridge-store-readonly-helper");
        std::fs::copy(&current_exe, &helper).unwrap();
        set_mode(&helper, 0o755);
        // The copy's write descriptor races every other test thread's fork: a child forked
        // while it is open keeps a writable duplicate until its own exec, and exec of the copy
        // is refused meanwhile (`ETXTBSY`). One exec that is not refused, here running no
        // test, proves no writer remains; the copy is never opened for writing again.
        let mut attempt = 1;
        loop {
            match std::process::Command::new(&helper)
                .args(["__text_file_busy_warm_up__", "--exact"])
                .output()
            {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 50 =>
                {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                outcome => {
                    outcome.expect("warm-up exec of the copied test binary");
                    break;
                }
            }
        }
        helper
    } else {
        current_exe
    };

    if drop_privileges {
        let owner_parent = directory.path().join("wrong-owner-parent");
        std::fs::create_dir(&owner_parent).unwrap();
        set_mode(&owner_parent, 0o777);
        let owner_path = owner_parent.join("history.sqlite");
        let output = std::process::Command::new(&test_executable)
            .arg("sqlite::r2f0a_history_tests::readonly_history_open_process_helper")
            .arg("--exact")
            .arg("--nocapture")
            .env("A2A_BRIDGE_TEST_READONLY_PATH", &owner_path)
            .env("A2A_BRIDGE_TEST_READONLY_EXPECT", "parent")
            .env("A2A_BRIDGE_TEST_READONLY_OPEN", "shared")
            .env("A2A_BRIDGE_TEST_PARENT_UID", "0")
            .uid(65_534)
            .gid(65_534)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "owner mismatch fixture failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let readonly_parent = directory.path().join("readonly-parent");
    std::fs::create_dir(&readonly_parent).unwrap();
    set_mode(&readonly_parent, 0o555);
    run_fixture(
        &test_executable,
        &readonly_parent.join("missing-lock.sqlite"),
        "parent",
        "shared",
        drop_privileges,
    );
    let missing_parent_ancestor = directory.path().join("readonly-missing-parent");
    std::fs::create_dir(&missing_parent_ancestor).unwrap();
    set_mode(&missing_parent_ancestor, 0o555);
    run_fixture(
        &test_executable,
        &missing_parent_ancestor
            .join("missing")
            .join("history.sqlite"),
        "parent",
        "shared",
        drop_privileges,
    );
    assert!(!missing_parent_ancestor.join("missing").exists());
    set_mode(&missing_parent_ancestor, 0o755);

    set_mode(&readonly_parent, 0o755);

    // The schema lock is deliberately present and writable in both cases:
    // failure comes from creating the absent database beneath the parent,
    // not from either auxiliary-lock path.
    let missing_lifetime_parent = directory.path().join("missing-lifetime-database");
    std::fs::create_dir(&missing_lifetime_parent).unwrap();
    let missing_lifetime_db = missing_lifetime_parent.join("history.sqlite");
    let missing_lifetime_lock = history_schema_lock_path(&missing_lifetime_db);
    std::fs::write(&missing_lifetime_lock, b"lock").unwrap();
    set_mode(&missing_lifetime_lock, 0o666);
    set_mode(&missing_lifetime_parent, 0o555);
    run_fixture(
        &test_executable,
        &missing_lifetime_db,
        "parent",
        "shared",
        drop_privileges,
    );
    set_mode(&missing_lifetime_parent, 0o755);

    let missing_concurrent_parent = directory.path().join("missing-concurrent-database");
    std::fs::create_dir(&missing_concurrent_parent).unwrap();
    let missing_concurrent_db = missing_concurrent_parent.join("history.sqlite");
    let missing_concurrent_lock = history_schema_lock_path(&missing_concurrent_db);
    std::fs::write(&missing_concurrent_lock, b"lock").unwrap();
    set_mode(&missing_concurrent_lock, 0o666);
    let missing_concurrent_attempts = history_attempt_lock_dir(&missing_concurrent_db);
    std::fs::create_dir(&missing_concurrent_attempts).unwrap();
    set_mode(&missing_concurrent_attempts, 0o777);
    set_mode(&missing_concurrent_parent, 0o555);
    run_fixture(
        &test_executable,
        &missing_concurrent_db,
        "parent",
        "concurrent",
        drop_privileges,
    );
    set_mode(&missing_concurrent_parent, 0o755);

    let readonly_lock_parent = directory.path().join("readonly-lock");
    std::fs::create_dir(&readonly_lock_parent).unwrap();
    set_mode(&readonly_lock_parent, 0o777);
    let readonly_lock_db = readonly_lock_parent.join("history.sqlite");
    let readonly_lock = history_schema_lock_path(&readonly_lock_db);
    std::fs::write(&readonly_lock, b"lock").unwrap();
    set_mode(&readonly_lock, 0o400);
    run_fixture(
        &test_executable,
        &readonly_lock_db,
        "lock",
        "shared",
        drop_privileges,
    );
    set_mode(&readonly_lock, 0o600);

    let readonly_db_parent = directory.path().join("readonly-database");
    std::fs::create_dir(&readonly_db_parent).unwrap();
    let readonly_db = readonly_db_parent.join("history.sqlite");
    drop(SqliteStore::open_shared_history(&readonly_db).unwrap());
    set_mode(&readonly_db_parent, 0o777);
    set_mode(&history_schema_lock_path(&readonly_db), 0o666);
    set_mode(&history_kind_lock_path(&readonly_db), 0o666);
    set_mode(&readonly_db, 0o444);
    run_fixture(
        &test_executable,
        &readonly_db,
        "database",
        "shared",
        drop_privileges,
    );
    set_mode(&readonly_db, 0o600);

    let readonly_concurrent_parent = directory.path().join("readonly-concurrent-database");
    std::fs::create_dir(&readonly_concurrent_parent).unwrap();
    let readonly_concurrent_db = readonly_concurrent_parent.join("history.sqlite");
    drop(SqliteStore::open_history(&readonly_concurrent_db).unwrap());
    set_mode(&readonly_concurrent_parent, 0o777);
    set_mode(&history_schema_lock_path(&readonly_concurrent_db), 0o666);
    set_mode(&history_attempt_lock_dir(&readonly_concurrent_db), 0o777);
    set_mode(&readonly_concurrent_db, 0o444);
    run_fixture(
        &test_executable,
        &readonly_concurrent_db,
        "database",
        "concurrent",
        drop_privileges,
    );
    set_mode(&readonly_concurrent_db, 0o600);

    let readonly_admission_parent = directory.path().join("readonly-admission-parent");
    std::fs::create_dir(&readonly_admission_parent).unwrap();
    let readonly_admission_db = readonly_admission_parent.join("history.sqlite");
    drop(SqliteStore::open_shared_history(&readonly_admission_db).unwrap());
    std::fs::remove_file(history_admission_lock_path(&readonly_admission_db)).unwrap();
    set_mode(&readonly_admission_db, 0o666);
    set_mode(&history_schema_lock_path(&readonly_admission_db), 0o666);
    set_mode(&history_kind_lock_path(&readonly_admission_db), 0o666);
    set_mode(&readonly_admission_parent, 0o555);
    run_fixture(
        &test_executable,
        &readonly_admission_db,
        "parent",
        "admin",
        drop_privileges,
    );
    set_mode(&readonly_admission_parent, 0o755);
    set_mode(&readonly_admission_db, 0o600);

    fn prepare_matrix_fixture(path: &std::path::Path, configured: bool) -> rusqlite::Connection {
        if configured {
            drop(SqliteStore::open_shared_history(path).unwrap());
        } else {
            drop(SqliteStore::open_platform_history(path).unwrap());
        }
        let keeper = rusqlite::Connection::open(path).unwrap();
        keeper
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                     PRAGMA wal_autocheckpoint=0;
                     CREATE TABLE IF NOT EXISTS b2_wal_fixture(value INTEGER);
                     INSERT INTO b2_wal_fixture VALUES(1);",
            )
            .unwrap();
        for lock in [
            history_schema_lock_path(path),
            history_kind_lock_path(path),
            history_admission_lock_path(path),
        ] {
            if !lock.exists() {
                std::fs::write(&lock, b"lock").unwrap();
            }
            set_mode(&lock, 0o666);
        }
        let attempts = history_attempt_lock_dir(path);
        if !attempts.exists() {
            std::fs::create_dir(&attempts).unwrap();
        }
        set_mode(&attempts, 0o700);
        let stale = attempts.join("attempt-b2-stale.lock");
        std::fs::write(&stale, b"").unwrap();
        set_mode(&stale, 0o666);
        let mut journal = path.as_os_str().to_os_string();
        journal.push("-journal");
        let journal = std::path::PathBuf::from(journal);
        if !journal.exists() {
            std::fs::write(&journal, b"").unwrap();
        }
        for entry in std::fs::read_dir(path.parent().unwrap()).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                set_mode(&entry.path(), 0o666);
            }
        }
        keeper
    }

    let configured_parent = directory.path().join("readonly-matrix-configured");
    std::fs::create_dir(&configured_parent).unwrap();
    let configured_path = configured_parent.join("history.sqlite");
    let configured_keeper = prepare_matrix_fixture(&configured_path, true);
    set_mode(&configured_parent, 0o555);
    for opener in ["untyped", "configured", "admin", "configured-admin"] {
        run_fixture(
            &test_executable,
            &configured_path,
            "parent",
            opener,
            drop_privileges,
        );
    }
    run_fixture(
        &test_executable,
        &configured_path,
        "parent",
        "configured-stats",
        drop_privileges,
    );
    set_mode(&configured_parent, 0o755);
    drop(configured_keeper);

    let platform_parent = directory.path().join("readonly-matrix-platform");
    std::fs::create_dir(&platform_parent).unwrap();
    let platform_path = platform_parent.join("history.sqlite");
    let platform_keeper = prepare_matrix_fixture(&platform_path, false);
    set_mode(&platform_parent, 0o555);
    for opener in ["platform", "concurrent", "platform-admin"] {
        run_fixture(
            &test_executable,
            &platform_path,
            "parent",
            opener,
            drop_privileges,
        );
    }
    set_mode(&platform_parent, 0o755);
    drop(platform_keeper);
}

#[cfg(unix)]
#[tokio::test]
async fn platform_history_files_and_attempt_leases_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        std::fs::metadata(directory.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let path = directory.path().join("history.sqlite");
    let store = SqliteStore::open_history(&path).unwrap();
    let row = parent_reservation();
    store.reserve(&row).await.unwrap();
    let attempt_lock = attempt_lock_path(&path, &row);
    assert!(attempt_lock.exists());
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(std::path::PathBuf::from(lock_path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(history_admission_lock_path(&path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(history_attempt_lock_dir(&path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(
            history_attempt_lock_dir(&path)
                .join(format!("{}.lock", row.identity.attempt_id.as_str()))
        )
        .unwrap()
        .permissions()
        .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(directory.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    store
        .terminalize(&row.identity.attempt_id, &terminal())
        .await
        .unwrap();
    assert!(
        !attempt_lock.exists(),
        "successful terminalization removes the exact attempt lock"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn attempt_lock_unlink_proves_zero_links_for_all_four_paths() {
    use bridge_core::workflow_history::{LedgerUnavailableReason as R, TerminalWrite};
    use fs2::FileExt as _;
    use std::sync::atomic::Ordering;

    fn proofs() -> usize {
        HISTORY_ATTEMPT_ZERO_LINK_PROOFS.load(Ordering::SeqCst)
    }

    // Normal release retains the exact in-memory lease fd through unlink.
    let normal_dir = tempfile::tempdir().unwrap();
    let normal_path = normal_dir.path().join("history.sqlite");
    let normal = SqliteStore::open_history(&normal_path).unwrap();
    let normal_row = parent_reservation();
    normal.reserve(&normal_row).await.unwrap();
    let before = proofs();
    assert_eq!(
        normal
            .terminalize(&normal_row.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    assert!(proofs() > before);

    // Reconciliation retains the fd returned by acquire_reconciliation_lease.
    let reconciliation_dir = tempfile::tempdir().unwrap();
    let reconciliation_path = reconciliation_dir.path().join("history.sqlite");
    let abandoned = SqliteStore::open_history(&reconciliation_path).unwrap();
    let reconciliation_row = parent_reservation();
    abandoned.reserve(&reconciliation_row).await.unwrap();
    drop(abandoned);
    let before = proofs();
    let reconciled = SqliteStore::open_history(&reconciliation_path).unwrap();
    assert!(proofs() > before);
    assert_eq!(
        reconciled
            .attempt(&reconciliation_row.identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .unwrap()
            .outcome,
        "interrupted"
    );

    // Retention has no in-memory fd: it opens without create, leases, and unlinks.
    let retention_dir = tempfile::tempdir().unwrap();
    let retention_path = retention_dir.path().join("history.sqlite");
    let retention = SqliteStore::open_history(&retention_path).unwrap();
    let retention_id =
        bridge_core::ids::AttemptId::parse("attempt-55555555555555555555555555555555").unwrap();
    drop(
        retention
            .history_attempt_lock_dir
            .as_ref()
            .unwrap()
            .open_lock(&retention_id, true)
            .unwrap()
            .unwrap(),
    );
    let before = proofs();
    retention
        .remove_history_attempt_lock_file(&retention_id)
        .unwrap();
    assert!(proofs() > before);

    // A stale-looking but live entry is never removed.
    let live_id =
        bridge_core::ids::AttemptId::parse("attempt-66666666666666666666666666666666").unwrap();
    let live = retention
        .history_attempt_lock_dir
        .as_ref()
        .unwrap()
        .open_lock(&live_id, true)
        .unwrap()
        .unwrap();
    live.try_lock_exclusive().unwrap();
    let before = proofs();
    assert_eq!(
        retention
            .remove_history_attempt_lock_file(&live_id)
            .unwrap_err()
            .reason,
        R::Locked
    );
    assert_eq!(proofs(), before);
    let live_path =
        history_attempt_lock_dir(&retention_path).join(format!("{}.lock", live_id.as_str()));
    assert!(live_path.exists());
    drop(live);
    retention
        .remove_history_attempt_lock_file(&live_id)
        .unwrap();

    // Idempotent replay likewise opens the stale artifact without create.
    let replay_dir = tempfile::tempdir().unwrap();
    let replay_path = replay_dir.path().join("history.sqlite");
    let replay = SqliteStore::open_history(&replay_path).unwrap();
    let replay_row = parent_reservation();
    replay.reserve(&replay_row).await.unwrap();
    assert_eq!(
        replay
            .terminalize(&replay_row.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    drop(
        replay
            .history_attempt_lock_dir
            .as_ref()
            .unwrap()
            .open_lock(&replay_row.identity.attempt_id, true)
            .unwrap()
            .unwrap(),
    );
    let before = proofs();
    assert_eq!(
        replay
            .terminalize(&replay_row.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Replayed
    );
    assert!(proofs() > before);
}

#[test]
fn configured_capacity_predicates_keep_byte_and_row_guards_independent() {
    use bridge_core::workflow_history::{
        CONFIGURED_SLOT_CHARGE, MAX_CHARGED_BYTES, MAX_TERMINAL_ROWS,
    };

    let production_slots = MAX_CHARGED_BYTES / CONFIGURED_SLOT_CHARGE;
    assert!(configured_capacity_available(
        (production_slots - 1) * CONFIGURED_SLOT_CHARGE,
        production_slots - 1,
    ));
    assert!(!configured_capacity_available(
        production_slots * CONFIGURED_SLOT_CHARGE,
        production_slots,
    ));
    assert!(
        !configured_capacity_available(0, MAX_TERMINAL_ROWS),
        "the independent row predicate is exercised without an impossible fixture"
    );
}

#[tokio::test]
async fn configured_byte_edge_terminalizes_existing_credit_and_refuses_new_active() {
    use bridge_core::workflow_history::{CONFIGURED_SLOT_CHARGE, MAX_CHARGED_BYTES};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-byte-edge.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let production_slots = MAX_CHARGED_BYTES / CONFIGURED_SLOT_CHARGE;
    let fixture_slots = production_slots - 1;
    {
        let mut conn = store.conn.lock().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "WITH RECURSIVE fill(n) AS (
                     VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
                 )
                 INSERT INTO attempt_identities(
                     attempt_id, execution_id, ordinal, task_id, owner_surface,
                     history_disposition)
                 SELECT printf('attempt-fill-%020d', n),
                        printf('exec-fill-%023d', n), 0, NULL, 'offline', 1
                 FROM fill",
            rusqlite::params![i64::try_from(fixture_slots).unwrap()],
        )
        .unwrap();
        tx.execute(
            "WITH RECURSIVE fill(n) AS (
                     VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
                 )
                 INSERT INTO workflow_attempt_summaries(
                     attempt_id, execution_id, ordinal, workflow, task_class, surface,
                     policy, workload_fingerprint, started_ms, status, prompt_acceptance,
                     pinned, charged_bytes, reservation_json)
                 SELECT printf('attempt-fill-%020d', n),
                        printf('exec-fill-%023d', n), 0, 'fixture', 'fixture', 'offline',
                        'r2f0a', 'shape-fixture', 1, 'active', 'not_dispatched',
                        0, 16384, '{}'
                 FROM fill",
            rusqlite::params![i64::try_from(fixture_slots).unwrap()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                 SELECT attempt_id, 1024 FROM workflow_attempt_summaries",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE workflow_history_allocation
                 SET charged_bytes=?1, slots_used=?2
                 WHERE singleton=1",
            rusqlite::params![
                i64::try_from(fixture_slots * CONFIGURED_SLOT_CHARGE).unwrap(),
                i64::try_from(fixture_slots).unwrap()
            ],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let mut edge = reservation();
    edge.pinned = true;
    store.reserve(&edge).await.unwrap();
    assert_eq!(
        store
            .terminalize(&edge.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    {
        let conn = store.conn.lock().unwrap();
        let counters: (i64, i64, i64) = conn
            .query_row(
                "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            counters,
            (
                i64::try_from(production_slots * CONFIGURED_SLOT_CHARGE).unwrap(),
                i64::try_from(production_slots).unwrap(),
                1,
            )
        );
    }

    let refused = parent_reservation();
    assert_eq!(
        store.reserve(&refused).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected
    );
    let conn = store.conn.lock().unwrap();
    let leaked: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![refused.identity.attempt_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(leaked, 0, "mandatory refusal must commit no identity");
}

#[tokio::test]
async fn configured_retained_out_identities_are_uncharged_and_do_not_brick_admission() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-identities.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    {
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "WITH RECURSIVE fill(n) AS (
                     VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<131072
                 )
                 INSERT INTO attempt_identities(
                     attempt_id, execution_id, ordinal, task_id, owner_surface,
                     history_disposition)
                 SELECT printf('attempt-tomb-%019d', n),
                        printf('exec-tomb-%022d', n), 0, NULL, 'offline', 1
                 FROM fill",
            [],
        )
        .unwrap();
        let allocation: (i64, i64) = conn
            .query_row(
                "SELECT charged_bytes, slots_used
                     FROM workflow_history_allocation WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(allocation, (0, 0));
    }

    let row = reservation();
    store.reserve(&row).await.unwrap();
    let conn = store.conn.lock().unwrap();
    let allocation: (i64, i64) = conn
        .query_row(
            "SELECT charged_bytes, slots_used
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(allocation, (17_408, 1));
}

#[tokio::test]
async fn configured_mutations_ignore_pinned_wal_reader_and_keep_slot_charge() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-reader.sqlite");
    drop(SqliteStore::open(&path).unwrap());
    let store = SqliteStore::open_shared_history(&path).unwrap();

    let reader = rusqlite::Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries",
            [],
            |row| row.get(0),
        )
        .unwrap();

    let row = reservation();
    store.reserve(&row).await.unwrap();
    store
        .mark_prompt_acceptance(&row.identity.attempt_id, "dispatch_uncertain")
        .await
        .unwrap();
    assert!(store
        .set_pinned(&row.identity.attempt_id, true)
        .await
        .unwrap());
    assert!(store
        .set_pinned(&row.identity.attempt_id, false)
        .await
        .unwrap());
    assert_eq!(
        store
            .terminalize(&row.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Applied
    );

    let conn = store.conn.lock().unwrap();
    let counters: (i64, i64, i64) = conn
        .query_row(
            "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(counters, (17_408, 1, 1));
    drop(conn);
    assert!(
        std::fs::metadata(format!("{}-wal", path.display()))
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false),
        "the control must retain a live WAL behind the pinned reader"
    );
    reader.execute_batch("ROLLBACK").unwrap();
}

#[tokio::test]
async fn configured_retention_reclaims_one_slot_but_never_identity_authority() {
    use bridge_core::workflow_history::{CONFIGURED_SLOT_CHARGE, RETENTION_DAYS};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-retention.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let old = parent_reservation();
    store.reserve(&old).await.unwrap();
    store
        .terminalize(&old.identity.attempt_id, &terminal())
        .await
        .unwrap();

    let mut replacement = child_reservation();
    replacement.started_ms = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    store.reserve(&replacement).await.unwrap();

    {
        let conn = store.conn.lock().unwrap();
        let counters: (i64, i64, i64) = conn
            .query_row(
                "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            counters,
            (i64::try_from(CONFIGURED_SLOT_CHARGE).unwrap(), 1, 0)
        );
        let retained: (i64, i64, i64) = conn
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                    (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                    (SELECT history_disposition FROM attempt_identities WHERE attempt_id=?1)",
                rusqlite::params![old.identity.attempt_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(retained, (0, 0, 1));
    }

    assert_eq!(
        store.reserve(&old).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Collision
    );
    let conn = store.conn.lock().unwrap();
    let unchanged: (i64, i64) = conn
        .query_row(
            "SELECT
                    (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                    (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1)",
            rusqlite::params![old.identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(unchanged, (0, 0));
}

#[tokio::test]
async fn optional_unavailable_disposition_forbids_later_backfill() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-unavailable.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    store
        .create_with_attempt_locator(
            &primary_task_record(&task, 1),
            &TaskAttemptLocator {
                identity: identity.clone(),
                telemetry_unavailable: None,
            },
        )
        .await
        .unwrap();
    store
        .mark_attempt_telemetry_unavailable(
            &task,
            &identity.attempt_id,
            bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected,
        )
        .await
        .unwrap();

    let mut row = reservation();
    row.identity = identity.clone();
    row.task_id = Some(task);
    row.surface = ExecutionSurface::ServedTask;
    assert_eq!(
        store.reserve(&row).await.unwrap_err().reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Collision
    );

    let conn = store.conn.lock().unwrap();
    let disposition: (i64, String) = conn
        .query_row(
            "SELECT history_disposition, history_unavailable_reason
                 FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(disposition, (2, "capacity_protected".to_owned()));
    let allocation: (i64, i64, i64) = conn
        .query_row(
            "SELECT charged_bytes, slots_used,
                        (SELECT COUNT(*) FROM workflow_history_attachment)
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(allocation, (0, 0, 0));
}

#[tokio::test]
async fn configured_reopen_refuses_counter_attachment_corruption_without_repair() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-corrupt.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    drop(store);

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=OFF; DELETE FROM workflow_history_attachment;")
        .unwrap();
    drop(conn);

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("configured writable reopen must recompute durable invariants");
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let attachments: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_history_attachment",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        attachments, 0,
        "validation must not silently repair corruption"
    );
}

#[test]
fn tagged_configured_coherent_byte_overflow_is_corruption_for_every_opener() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-coherent-overflow.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    {
        let conn = store.conn.lock().unwrap();
        conn.execute_batch("PRAGMA ignore_check_constraints=ON;")
            .unwrap();
        insert_configured_fixture_rows(&conn, 7_711);
    }
    drop(store);

    assert_configured_openers_refuse_unchanged(&path, R::Corruption);
    let persisted: (i64, i64, i64) = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used,
                        (SELECT COUNT(*) FROM workflow_attempt_summaries)
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(persisted, (134_233_088, 7_711, 7_711));
}

#[test]
fn tagged_configured_counter_bounds_are_corruption_for_every_opener() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for (name, mutation) in [
        (
            "charged-negative",
            "UPDATE workflow_history_allocation SET charged_bytes=-1 WHERE singleton=1",
        ),
        (
            "slots-negative",
            "UPDATE workflow_history_allocation SET slots_used=-1 WHERE singleton=1",
        ),
        (
            "terminal-negative",
            "UPDATE workflow_history_allocation SET terminal_rows=-1 WHERE singleton=1",
        ),
        (
            "slots-over-limit",
            "UPDATE workflow_history_allocation SET slots_used=100001 WHERE singleton=1",
        ),
        (
            "terminal-over-slots",
            "UPDATE workflow_history_allocation SET terminal_rows=1 WHERE singleton=1",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{name}.sqlite"));
        drop(SqliteStore::open_shared_history(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA ignore_check_constraints=ON;")
            .unwrap();
        conn.execute(mutation, []).unwrap();
        drop(conn);

        assert_configured_openers_refuse_unchanged(&path, R::Corruption);
    }
}

#[test]
fn tagged_configured_counter_storage_classes_are_typed_corruption() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for column in ["charged_bytes", "slots_used", "terminal_rows"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{column}-text.sqlite"));
        drop(SqliteStore::open_shared_history(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA ignore_check_constraints=ON;")
            .unwrap();
        conn.execute(
            &format!(
                "UPDATE workflow_history_allocation
                     SET {column}='not-an-integer' WHERE singleton=1"
            ),
            [],
        )
        .unwrap();
        drop(conn);

        assert_configured_openers_refuse_unchanged(&path, R::Corruption);
    }
}

#[test]
fn tagged_configured_impossible_fixed_fields_are_typed_corruption() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for (name, mutation) in [
        (
            "kind",
            "UPDATE workflow_history_allocation SET allocation_kind='CONFIGURED'",
        ),
        (
            "state",
            "UPDATE workflow_history_allocation SET allocation_state='READY'",
        ),
        (
            "version",
            "UPDATE workflow_history_allocation SET accounting_version=2",
        ),
        (
            "byte-limit",
            "UPDATE workflow_history_allocation SET byte_limit=134217727",
        ),
        (
            "slot-limit",
            "UPDATE workflow_history_allocation SET slot_limit=99999",
        ),
        (
            "summary-charge",
            "UPDATE workflow_history_allocation SET summary_charge=16383",
        ),
        (
            "attachment-charge",
            "UPDATE workflow_history_allocation SET attachment_charge=1023",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{name}.sqlite"));
        drop(SqliteStore::open_shared_history(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA ignore_check_constraints=ON;")
            .unwrap();
        conn.execute(mutation, []).unwrap();
        drop(conn);

        assert_configured_openers_refuse_unchanged(&path, R::Corruption);
    }
}

#[test]
fn tagged_configured_lookalike_schema_is_migration_without_mutation() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-lookalike.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE workflow_history_allocation;
             CREATE TABLE workflow_history_allocation (
                 singleton INTEGER PRIMARY KEY,
                 allocation_kind TEXT NOT NULL,
                 allocation_state TEXT NOT NULL,
                 accounting_version INTEGER NOT NULL,
                 byte_limit INTEGER NOT NULL,
                 slot_limit INTEGER NOT NULL,
                 summary_charge INTEGER NOT NULL,
                 attachment_charge INTEGER NOT NULL,
                 charged_bytes INTEGER NOT NULL,
                 slots_used INTEGER NOT NULL,
                 terminal_rows INTEGER NOT NULL
             );
             INSERT INTO workflow_history_allocation VALUES(
                 1, 'configured', 'ready', 1, 134217728, 100000,
                 16384, 1024, 0, 0, 0);",
    )
    .unwrap();
    drop(conn);

    assert_configured_openers_refuse_unchanged(&path, R::Migration);
}

#[test]
fn weak_schema_precedes_impossible_row_classification() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("weak-schema-impossible-row.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE workflow_history_allocation;
             CREATE TABLE workflow_history_allocation (
                 singleton INTEGER PRIMARY KEY,
                 allocation_kind TEXT NOT NULL,
                 allocation_state TEXT NOT NULL,
                 accounting_version INTEGER NOT NULL,
                 byte_limit INTEGER NOT NULL,
                 slot_limit INTEGER NOT NULL,
                 summary_charge INTEGER NOT NULL,
                 attachment_charge INTEGER NOT NULL,
                 charged_bytes INTEGER NOT NULL,
                 slots_used INTEGER NOT NULL,
                 terminal_rows INTEGER NOT NULL
             );
             INSERT INTO workflow_history_allocation VALUES(
                 1, 'CONFIGURED', 'ready', 1, 134217728, 100000,
                 16384, 1024, 0, 0, 0);",
    )
    .unwrap();
    drop(conn);

    assert_configured_openers_refuse_unchanged(&path, R::Migration);
}

#[test]
fn allocation_discovery_rejects_case_variant_table_and_same_name_view() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    for (name, replacement) in [
        (
            "case-variant-table",
            "ALTER TABLE workflow_history_allocation
                     RENAME TO allocation_case_staging;
                 ALTER TABLE allocation_case_staging
                     RENAME TO WORKFLOW_HISTORY_ALLOCATION;",
        ),
        (
            "same-name-view",
            "DROP TABLE workflow_history_allocation;
                 CREATE VIEW workflow_history_allocation(
                     singleton, allocation_kind, allocation_state, accounting_version,
                     byte_limit, slot_limit, summary_charge, attachment_charge,
                     charged_bytes, slots_used, terminal_rows
                 ) AS SELECT 1, 'configured', 'ready', 1, 134217728, 100000,
                             16384, 1024, 0, 0, 0;",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{name}.sqlite"));
        drop(SqliteStore::open_shared_history(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(replacement).unwrap();
        drop(conn);

        assert_configured_openers_refuse_unchanged(&path, R::Migration);
    }
}

#[test]
fn tagged_schema_normalization_preserves_quoted_check_literals() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-altered-literal.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE workflow_history_allocation;
             CREATE TABLE workflow_history_allocation (
                 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                 allocation_kind TEXT NOT NULL
                     CHECK(allocation_kind IN ('CONFIGURED','platform')),
                 allocation_state TEXT NOT NULL
                     CHECK(allocation_state IN ('migrating','ready')),
                 accounting_version INTEGER NOT NULL CHECK(accounting_version=1),
                 byte_limit INTEGER NOT NULL CHECK(byte_limit=134217728),
                 slot_limit INTEGER NOT NULL CHECK(slot_limit=100000),
                 summary_charge INTEGER NOT NULL CHECK(summary_charge=16384),
                 attachment_charge INTEGER NOT NULL CHECK(attachment_charge=1024),
                 charged_bytes INTEGER NOT NULL
                     CHECK(charged_bytes>=0 AND charged_bytes<=byte_limit),
                 slots_used INTEGER NOT NULL
                     CHECK(slots_used>=0 AND slots_used<=slot_limit),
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
             PRAGMA ignore_check_constraints=ON;
             INSERT INTO workflow_history_allocation VALUES(
                 1, 'configured', 'ready', 1, 134217728, 100000,
                 16384, 1024, 0, 0, 0);",
    )
    .unwrap();
    drop(conn);

    assert_configured_openers_refuse_unchanged(&path, R::Migration);
}

#[test]
fn allocation_schema_tokens_preserve_boundaries_and_quoted_contents() {
    assert_eq!(
        schema_sql_tokens("singleton INTEGER \n PRIMARY\tKEY"),
        schema_sql_tokens("SINGLETON integer primary key")
    );
    assert_ne!(
        schema_sql_tokens("singleton INTEGER PRIMARY KEY"),
        schema_sql_tokens("singleton INTEGERPRIMARY KEY")
    );
    assert_ne!(
        schema_sql_tokens("charged_bytes<=byte_limit"),
        schema_sql_tokens("charged_bytes< =byte_limit")
    );
    assert_eq!(
        schema_sql_tokens("SELECT \"Case\"\"Name\", 'it''s'"),
        schema_sql_tokens("select \"Case\"\"Name\", 'it''s'")
    );
    assert_ne!(
        schema_sql_tokens("SELECT 'configured'"),
        schema_sql_tokens("SELECT 'CONFIGURED'")
    );
    assert!(schema_sql_tokens("SELECT 'unterminated").is_none());
    assert!(schema_sql_tokens("SELECT 1 -- comment").is_none());
    assert!(schema_sql_tokens("SELECT 1 /* comment */").is_none());
    assert!(schema_sql_tokens("SELECT @unknown").is_none());
}

#[test]
fn tagged_configured_fused_primary_key_schema_is_migration_without_mutation() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-fused-primary-key.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    let weak_ddl = CANONICAL_HISTORY_ALLOCATION_DDL.replacen(
        "singleton INTEGER PRIMARY KEY",
        "singleton INTEGERPRIMARY KEY",
        1,
    );
    assert_ne!(
        schema_sql_tokens(CANONICAL_HISTORY_ALLOCATION_DDL),
        schema_sql_tokens(&weak_ddl)
    );

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("DROP TABLE workflow_history_allocation;")
        .unwrap();
    conn.execute_batch(&weak_ddl).unwrap();
    conn.execute(
        "INSERT INTO workflow_history_allocation VALUES(
                 1, 'configured', 'ready', 1, 134217728, 100000,
                 16384, 1024, 0, 0, 0)",
        [],
    )
    .unwrap();
    let (declared_type, primary_key): (String, i64) = conn
        .query_row(
            "SELECT type, pk FROM pragma_table_info('workflow_history_allocation')
                 WHERE name='singleton'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(declared_type, "INTEGERPRIMARY KEY");
    assert_eq!(
        primary_key, 0,
        "SQLite must prove the fused type lacks the canonical primary key"
    );
    drop(conn);

    assert_configured_openers_refuse_unchanged(&path, R::Migration);
}

#[test]
fn tagged_allocation_requires_exactly_one_row() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-extra-allocation.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA ignore_check_constraints=ON;")
        .unwrap();
    conn.execute(
        "INSERT INTO workflow_history_allocation VALUES(
                 2, 'configured', 'ready', 1, 134217728, 100000,
                 16384, 1024, 0, 0, 0)",
        [],
    )
    .unwrap();
    drop(conn);

    assert_configured_openers_refuse_unchanged(&path, R::Corruption);
}

#[test]
fn canonical_configured_immediately_below_limit_opens_on_every_surface() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-below-limit.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    {
        let conn = store.conn.lock().unwrap();
        insert_configured_fixture_rows(&conn, 7_710);
    }
    drop(store);

    drop(SqliteStore::open_configured_history_read_only(&path).unwrap());
    drop(SqliteStore::open_configured_history_admin(&path).unwrap());
    drop(SqliteStore::open_shared_history(&path).unwrap());
}

#[test]
fn configured_legacy_migration_normalizes_summary_and_attachment_charge() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-legacy-charge.sqlite");
    let legacy = SqliteStore::open(&path).unwrap();
    {
        let conn = legacy.conn.lock().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        conn.execute(
            "INSERT INTO attempt_identities(
                     attempt_id, execution_id, ordinal, owner_surface, history_disposition)
                 VALUES('attempt-legacy-charge','exec-legacy-charge',0,'offline',1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_attempt_summaries(
                     attempt_id, execution_id, ordinal, workflow, task_class, surface,
                     policy, workload_fingerprint, started_ms, completed_ms, status,
                     prompt_acceptance, pinned, charged_bytes, reservation_json, terminal_json)
                 VALUES('attempt-legacy-charge','exec-legacy-charge',0,'legacy','legacy',
                        'offline','r2f0a','shape-legacy',1,2,'terminal',
                        'not_dispatched',0,7,'{}','{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                 VALUES('attempt-orphan-legacy-charge', 1024)",
            [],
        )
        .unwrap();
    }
    drop(legacy);

    let configured = SqliteStore::open_shared_history(&path).unwrap();
    let conn = configured.conn.lock().unwrap();
    let normalized: (i64, i64, i64, i64, i64) = conn
        .query_row(
            "SELECT summary.charged_bytes, attachment.charged_bytes,
                        allocation.charged_bytes, allocation.slots_used,
                        allocation.terminal_rows
                 FROM workflow_attempt_summaries summary
                 JOIN workflow_history_attachment attachment USING(attempt_id)
                 JOIN workflow_history_allocation allocation ON allocation.singleton=1
                 WHERE summary.attempt_id='attempt-legacy-charge'",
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
        .unwrap();
    assert_eq!(normalized, (16_384, 1_024, 17_408, 1, 1));
    let orphan: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_history_attachment
                 WHERE attempt_id='attempt-orphan-legacy-charge'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(orphan, 0, "legacy attachment state must be rebuilt exactly");
}

#[test]
fn configured_migration_preserves_caller_journal_and_header_policy() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-policy.sqlite");
    let primary = SqliteStore::open(&path).unwrap();
    {
        let conn = primary.conn.lock().unwrap();
        conn.execute_batch("PRAGMA application_id=4242; PRAGMA user_version=17;")
            .unwrap();
    }
    drop(primary);

    let configured = SqliteStore::open_shared_history(&path).unwrap();
    let conn = configured.conn.lock().unwrap();
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    let application_id: i64 = conn
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .unwrap();
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "wal");
    assert_eq!(application_id, 4242);
    assert_eq!(user_version, 17);
}

#[tokio::test]
async fn platform_legacy_migration_normalizes_inflated_active_and_pinned_charges() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-legacy-charges.sqlite");
    let legacy = SqliteStore::open(&path).unwrap();
    {
        let conn = legacy.conn.lock().unwrap();
        for (attempt, execution, status, pinned, charge) in [
            (
                "attempt-platform-active",
                "exec-platform-active",
                "active",
                0,
                134_217_728,
            ),
            (
                "attempt-platform-pinned",
                "exec-platform-pinned",
                "terminal",
                1,
                67_108_864,
            ),
        ] {
            conn.execute(
                "INSERT INTO attempt_identities(
                         attempt_id, execution_id, ordinal, owner_surface, history_disposition)
                     VALUES(?1, ?2, 0, 'offline', 1)",
                rusqlite::params![attempt, execution],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO workflow_attempt_summaries(
                         attempt_id, execution_id, ordinal, workflow, task_class, surface,
                         policy, workload_fingerprint, started_ms, completed_ms, status,
                         prompt_acceptance, pinned, charged_bytes, reservation_json, terminal_json)
                     VALUES(?1, ?2, 0, 'legacy', 'legacy', 'offline', 'r2f0a',
                            'shape-legacy', 1,
                            CASE WHEN ?3='terminal' THEN 2 ELSE NULL END,
                            ?3, 'not_dispatched', ?4, ?5, '{}',
                            CASE WHEN ?3='terminal' THEN '{}' ELSE NULL END)",
                rusqlite::params![attempt, execution, status, pinned, charge],
            )
            .unwrap();
        }
    }
    drop(legacy);
    assert!(std::fs::metadata(&path).unwrap().len() < 4 * 1024 * 1024);

    let platform = SqliteStore::open_platform_history(&path).unwrap();
    let charges: Vec<i64> = {
        let conn = platform.conn.lock().unwrap();
        let mut statement = conn
            .prepare(
                "SELECT charged_bytes FROM workflow_attempt_summaries
                     ORDER BY attempt_id",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(charges, vec![16_384, 16_384]);
    let allocation: (i64, i64, i64) = platform
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(allocation, (0, 0, 0));
    platform.reserve(&reservation()).await.unwrap();
}

#[tokio::test]
async fn tagged_platform_reopen_normalizes_inflated_active_and_pinned_charges() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("platform-tagged-legacy-charges.sqlite");
    let platform = SqliteStore::open_platform_history(&path).unwrap();
    let active = reservation_with_ids(
        "exec-f7111111111111111111111111111111",
        "attempt-f7111111111111111111111111111111",
    );
    let pinned = reservation_with_ids(
        "exec-f7222222222222222222222222222222",
        "attempt-f7222222222222222222222222222222",
    );
    platform.reserve(&active).await.unwrap();
    platform.reserve(&pinned).await.unwrap();
    platform
        .terminalize(&pinned.identity.attempt_id, &terminal())
        .await
        .unwrap();
    platform
        .set_pinned(&pinned.identity.attempt_id, true)
        .await
        .unwrap();
    {
        let conn = platform.conn.lock().unwrap();
        conn.execute(
            "UPDATE workflow_attempt_summaries
                 SET charged_bytes=CASE status
                     WHEN 'active' THEN 134217728 ELSE 67108864 END",
            [],
        )
        .unwrap();
    }
    drop(platform);
    assert!(std::fs::metadata(&path).unwrap().len() < 4 * 1024 * 1024);

    let platform = SqliteStore::open_platform_history(&path).unwrap();
    let persisted: Vec<(String, i64)> = {
        let conn = platform.conn.lock().unwrap();
        let mut statement = conn
            .prepare(
                "SELECT status, charged_bytes FROM workflow_attempt_summaries
                     ORDER BY attempt_id",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        persisted,
        vec![
            ("active".to_owned(), 16_384),
            ("terminal".to_owned(), 16_384)
        ]
    );
    let allocation: (i64, i64, i64) = platform
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(allocation, (0, 0, 0));

    let admitted = reservation_with_ids(
        "exec-f7333333333333333333333333333333",
        "attempt-f7333333333333333333333333333333",
    );
    platform.reserve(&admitted).await.unwrap();
}

#[cfg(unix)]
#[test]
fn platform_capacity_preflight_precedes_database_mutation() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-oversized-legacy.sqlite");
    let canonical_path = canonical_fixture_path(&path);
    let legacy = SqliteStore::open(&path).unwrap();
    {
        let conn = legacy.conn.lock().unwrap();
        conn.execute_batch("CREATE TABLE platform_padding(payload BLOB NOT NULL);")
            .unwrap();
        conn.execute(
            "INSERT INTO platform_padding(payload) VALUES(zeroblob(?1))",
            rusqlite::params![57_i64 * 1024 * 1024],
        )
        .unwrap();
        let checkpoint: (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(checkpoint.0, 0);
        let mode: String = conn
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
    drop(legacy);

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let main_bytes = std::fs::metadata(&path).unwrap().len();
    assert!(main_bytes > 56 * 1024 * 1024);
    let assert_unmutated = || {
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.len(), main_bytes);
        assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
        assert!(!history_admission_lock_path(&path).exists());
        assert!(!history_attempt_lock_dir(&path).exists());
        let conn = rusqlite::Connection::open_with_flags(
            &canonical_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .unwrap();
        let allocation_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name=?1",
                rusqlite::params!["workflow_history_allocation"],
                |row| row.get(0),
            )
            .unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!((allocation_tables, mode.as_str()), (0, "delete"));
    };

    assert_eq!(
        SqliteStore::open_history(&path).err().unwrap().reason,
        R::CapacityProtected
    );
    assert_unmutated();
    assert_eq!(
        SqliteStore::open_platform_history(&path)
            .err()
            .unwrap()
            .reason,
        R::CapacityProtected
    );
    assert_unmutated();
}

#[cfg(unix)]
#[test]
fn platform_sidecar_capacity_preflight_precedes_database_mutation() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-oversized-sidecar.sqlite");
    let legacy = SqliteStore::open(&path).unwrap();
    {
        let conn = legacy.conn.lock().unwrap();
        let checkpoint: (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(checkpoint.0, 0);
        let mode: String = conn
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
    drop(legacy);

    let mut shm_name = path.as_os_str().to_os_string();
    shm_name.push("-shm");
    let shm_path = std::path::PathBuf::from(shm_name);
    let shm = std::fs::File::create(&shm_path).unwrap();
    shm.set_len(61 * 1024 * 1024).unwrap();
    drop(shm);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    std::fs::set_permissions(&shm_path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let main_bytes = std::fs::metadata(&path).unwrap().len();

    assert_eq!(
        SqliteStore::open_history(&path).err().unwrap().reason,
        R::CapacityProtected
    );
    assert_eq!(std::fs::metadata(&path).unwrap().len(), main_bytes);
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        std::fs::metadata(&shm_path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert!(!history_admission_lock_path(&path).exists());
    assert!(!history_attempt_lock_dir(&path).exists());
    let allocation_tables: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name=?1",
            rusqlite::params!["workflow_history_allocation"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(allocation_tables, 0);
}

#[cfg(unix)]
#[test]
fn history_owned_lock_permissions_are_descriptor_bound() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::{symlink, PermissionsExt};

    let directory = tempfile::tempdir().unwrap();
    let lock_path = directory.path().join("history.lock");
    let pinned_path = directory.path().join("history.lock.pinned");
    let victim = directory.path().join("victim");
    std::fs::write(&lock_path, b"lock").unwrap();
    std::fs::write(&victim, b"victim").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();

    let lock = open_history_owned_file(&lock_path, R::Open, R::ReadOnlyLock).unwrap();
    std::fs::rename(&lock_path, &pinned_path).unwrap();
    symlink(&victim, &lock_path).unwrap();
    set_history_file_permissions(&lock, 0o640, R::ReadOnlyLock).unwrap();

    assert_eq!(
        std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
        0o644,
        "a swapped lock pathname must not redirect permission changes"
    );
    assert_eq!(
        std::fs::metadata(&pinned_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn configured_history_reopens_through_symlinked_ancestor() {
    use std::os::unix::fs::{symlink, MetadataExt as _};

    let directory = tempfile::tempdir().unwrap();
    let real_parent = directory.path().join("real-configured");
    std::fs::create_dir(&real_parent).unwrap();
    assert_eq!(std::fs::metadata(&real_parent).unwrap().uid(), unsafe {
        libc::geteuid()
    });
    let alias_parent = directory.path().join("configured-alias");
    symlink(&real_parent, &alias_parent).unwrap();
    let supplied = alias_parent.join("history.sqlite");
    let canonical = std::fs::canonicalize(&real_parent)
        .unwrap()
        .join("history.sqlite");

    assert_canonical_history_path(
        SqliteStore::open_shared_history(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_shared_history(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_history_read_only(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_configured_history_read_only(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_history_admin(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_configured_history_admin(&supplied).unwrap(),
        &canonical,
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn selected_platform_history_bootstraps_and_reopens_through_symlinked_ancestor() {
    use std::os::unix::fs::{symlink, MetadataExt as _};

    let directory = tempfile::tempdir().unwrap();
    let real_parent = directory.path().join("real-platform");
    std::fs::create_dir(&real_parent).unwrap();
    assert_eq!(std::fs::metadata(&real_parent).unwrap().uid(), unsafe {
        libc::geteuid()
    });
    let alias_parent = directory.path().join("platform-alias");
    symlink(&real_parent, &alias_parent).unwrap();
    let supplied = alias_parent
        .join("opaque")
        .join("state")
        .join("workflow-history.sqlite");
    let canonical = std::fs::canonicalize(&real_parent)
        .unwrap()
        .join("opaque")
        .join("state")
        .join("workflow-history.sqlite");
    let selection = selected_history(supplied.clone());

    assert_canonical_history_path(selection.open_concurrent().unwrap(), &canonical);
    assert_canonical_history_path(selection.open_concurrent().unwrap(), &canonical);
    assert_canonical_history_path(selection.open_lifetime().unwrap(), &canonical);
    assert_canonical_history_path(SqliteStore::open_history(&supplied).unwrap(), &canonical);
    assert_canonical_history_path(
        SqliteStore::open_platform_history(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_history_read_only(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_platform_history_read_only(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_history_admin(&supplied).unwrap(),
        &canonical,
    );
    assert_canonical_history_path(
        SqliteStore::open_platform_history_admin(&supplied).unwrap(),
        &canonical,
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn ancestor_alias_wrong_kind_openers_refuse_without_schema_or_namespace_mutation() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::symlink;

    let configured_root = tempfile::tempdir().unwrap();
    let configured_parent = configured_root.path().join("configured-real");
    std::fs::create_dir(&configured_parent).unwrap();
    let configured_alias = configured_root.path().join("configured-alias");
    symlink(&configured_parent, &configured_alias).unwrap();
    let configured_supplied = configured_alias.join("history.sqlite");
    drop(SqliteStore::open_shared_history(&configured_supplied).unwrap());
    let configured_canonical = canonical_fixture_path(&configured_parent.join("history.sqlite"));
    let configured_before =
        refusal_state_snapshot(&configured_canonical, &[configured_root.path()]);
    assert!(configured_before.parent_proof_residue.is_empty());
    assert!(configured_before.attempt_locks.is_none());
    assert_plain_error(
        SqliteStore::open_history(&configured_supplied)
            .err()
            .unwrap(),
        R::Migration,
    );
    assert_refusal_state_unchanged(
        &configured_before,
        &configured_canonical,
        &[configured_root.path()],
    );
    assert_plain_error(
        SqliteStore::open_platform_history(&configured_supplied)
            .err()
            .unwrap(),
        R::Migration,
    );
    assert_refusal_state_unchanged(
        &configured_before,
        &configured_canonical,
        &[configured_root.path()],
    );

    let platform_root = tempfile::tempdir().unwrap();
    let platform_parent = platform_root.path().join("platform-real");
    std::fs::create_dir(&platform_parent).unwrap();
    let platform_alias = platform_root.path().join("platform-alias");
    symlink(&platform_parent, &platform_alias).unwrap();
    let platform_supplied = platform_alias.join("history.sqlite");
    drop(SqliteStore::open_platform_history(&platform_supplied).unwrap());
    let platform_canonical = canonical_fixture_path(&platform_parent.join("history.sqlite"));
    let platform_before = refusal_state_snapshot(&platform_canonical, &[platform_root.path()]);
    assert!(platform_before.parent_proof_residue.is_empty());
    assert_plain_error(
        SqliteStore::open_shared_history(&platform_supplied)
            .err()
            .unwrap(),
        R::Migration,
    );
    assert_refusal_state_unchanged(
        &platform_before,
        &platform_canonical,
        &[platform_root.path()],
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn canonical_probe_reobserves_absence_after_raw_prevalidation() {
    use std::os::unix::fs::symlink;

    fn run(remove_original: bool) {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        let replacement = directory.path().join("replacement");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&replacement).unwrap();
        let alias = directory.path().join("alias");
        symlink(&original, &alias).unwrap();
        let supplied = alias.join("history.sqlite");
        drop(SqliteStore::open_shared_history(&supplied).unwrap());
        let original_database = canonical_fixture_path(&original.join("history.sqlite"));
        let (_guard, reached, proceed) = arm_history_prevalidation_pause(&supplied);
        let candidate = supplied.clone();
        let opener = std::thread::spawn(move || {
            prevalidate_tagged_history_path(
                &candidate,
                Some(HistoryAllocationKind::Configured),
                false,
            )
        });
        reached
            .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
            .expect("raw prevalidation did not reach its one-shot pause");
        if remove_original {
            std::fs::remove_file(&original_database).unwrap();
        } else {
            std::fs::remove_file(&alias).unwrap();
            symlink(&replacement, &alias).unwrap();
        }
        proceed.send(()).unwrap();
        assert_eq!(opener.join().unwrap().unwrap(), None);
        assert!(
            std::fs::read_dir(&replacement).unwrap().next().is_none(),
            "the absent canonical replacement must remain untouched"
        );
    }

    run(false);
    run(true);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn canonical_probe_rejects_retargeted_final_alias_and_wrong_types() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    for case in ["symlink", "fifo", "directory"] {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        let replacement = directory.path().join("replacement");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&replacement).unwrap();
        let alias = directory.path().join("alias");
        symlink(&original, &alias).unwrap();
        let supplied = alias.join("history.sqlite");
        drop(SqliteStore::open_shared_history(&supplied).unwrap());
        let victim = directory.path().join("victim");
        std::fs::write(&victim, b"victim-bytes").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o640)).unwrap();
        let victim_mode = std::fs::symlink_metadata(&victim)
            .unwrap()
            .permissions()
            .mode();
        let target = replacement.join("history.sqlite");
        match case {
            "symlink" => symlink(&victim, &target).unwrap(),
            "fifo" => {
                let name = std::ffi::CString::new(target.as_os_str().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            }
            "directory" => std::fs::create_dir(&target).unwrap(),
            _ => unreachable!(),
        }
        let (_guard, reached, proceed) = arm_history_prevalidation_pause(&supplied);
        let candidate = supplied.clone();
        let opener = std::thread::spawn(move || {
            prevalidate_tagged_history_path(
                &candidate,
                Some(HistoryAllocationKind::Configured),
                false,
            )
        });
        reached
            .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
            .expect("raw prevalidation did not reach its one-shot pause");
        std::fs::remove_file(&alias).unwrap();
        symlink(&replacement, &alias).unwrap();
        let target_link = (case == "symlink").then(|| std::fs::read_link(&target).unwrap());
        let before = refusal_state_snapshot(&target, &[directory.path()]);
        assert!(before.parent_proof_residue.is_empty());
        proceed.send(()).unwrap();
        assert_plain_error(opener.join().unwrap().unwrap_err(), R::Open);
        assert_refusal_state_unchanged(&before, &target, &[directory.path()]);
        assert_eq!(std::fs::read(&victim).unwrap(), b"victim-bytes");
        assert_eq!(
            std::fs::symlink_metadata(&victim)
                .unwrap()
                .permissions()
                .mode(),
            victim_mode
        );
        if let Some(target_link) = target_link {
            assert_eq!(std::fs::read_link(&target).unwrap(), target_link);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn public_platform_writer_retargets_to_live_untagged_wal_and_migrates_under_lock() {
    use fs2::FileExt as _;
    use std::os::unix::fs::{symlink, OpenOptionsExt as _, PermissionsExt as _};

    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("original");
    let replacement = directory.path().join("replacement");
    std::fs::create_dir(&original).unwrap();
    std::fs::create_dir(&replacement).unwrap();
    let alias = directory.path().join("alias");
    symlink(&original, &alias).unwrap();
    let supplied = alias.join("history.sqlite");
    drop(SqliteStore::open_shared_history(&supplied).unwrap());

    let target = canonical_fixture_path(&replacement.join("history.sqlite"));
    let primary = SqliteStore::open(&target).unwrap();
    let reader = rusqlite::Connection::open(&target).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries",
            [],
            |row| row.get(0),
        )
        .unwrap();
    {
        let connection = primary.conn.lock().unwrap();
        connection
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0;
                     CREATE TABLE current_wal_marker(value INTEGER NOT NULL);
                     INSERT INTO current_wal_marker VALUES(1);",
            )
            .unwrap();
    }
    assert!(
        std::fs::metadata(with_suffix(&target, "-wal"))
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false),
        "live untagged writer did not retain its newest commit in WAL"
    );
    let stale_directory = tempfile::tempdir().unwrap();
    let stale_main = stale_directory.path().join("history.sqlite");
    std::fs::copy(&target, &stale_main).unwrap();
    let stale_connection = rusqlite::Connection::open(&stale_main).unwrap();
    let stale_marker: Option<i64> = stale_connection
        .query_row("SELECT COUNT(*) FROM current_wal_marker", [], |row| {
            row.get(0)
        })
        .ok();
    assert_ne!(
        stale_marker,
        Some(1),
        "the control requires newest committed state to exist only in live WAL"
    );
    drop(stale_connection);

    let victim = directory.path().join("victim");
    std::fs::write(&victim, b"victim-bytes").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o640)).unwrap();
    let victim_mode = std::fs::metadata(&victim).unwrap().permissions().mode();
    let unrelated = replacement.join("unrelated-wal");
    std::fs::write(&unrelated, b"unrelated").unwrap();

    let (_raw_control, raw_reached, raw_proceed) = arm_history_prevalidation_pause(&supplied);
    let (_initial_control, initial_reached, initial_proceed) =
        arm_platform_open_after_initial_probe(&target);
    let (_migration_control, under_lock, migrate, blocked) = arm_platform_open_control(
        &target,
        PlatformOpenPausePoint::WhileUntaggedUnderSchemaLock,
    );
    let opener_path = supplied.clone();
    let opener = std::thread::spawn(move || SqliteStore::open_history(&opener_path));
    raw_reached
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("raw prevalidation did not observe configured A");
    std::fs::remove_file(&alias).unwrap();
    symlink(&replacement, &alias).unwrap();
    let before_inspection = refusal_state_snapshot(&target, &[directory.path()]);
    assert!(before_inspection.parent_proof_residue.is_empty());
    raw_proceed.send(()).unwrap();

    initial_reached
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("public opener did not finish canonical live-WAL inspection");
    assert_sqlite_inspection_effects_only(&before_inspection, &target, &[directory.path()]);
    initial_proceed.send(()).unwrap();
    blocked
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("public opener did not wait on the canonical primary lock");
    reader.execute_batch("ROLLBACK").unwrap();
    drop(reader);
    drop(primary);

    under_lock
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("public opener did not reprobe untagged state under the canonical lock");
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let independent_lock = options.open(history_schema_lock_path(&target)).unwrap();
    let lock_error = independent_lock
        .try_lock_exclusive()
        .expect_err("public opener did not hold the canonical lock");
    assert_eq!(lock_error.kind(), std::io::ErrorKind::WouldBlock);
    migrate.send(()).unwrap();

    let store = opener
        .join()
        .unwrap()
        .expect("public platform writer must migrate current live-WAL state");
    assert_eq!(store.history_path.as_deref(), Some(target.as_path()));
    drop(store);
    validate_history_allocation_path(&target, HistoryAllocationKind::Platform, false).unwrap();
    let connection = rusqlite::Connection::open(&target).unwrap();
    let allocation: (i64, String, String, i64, i64, i64) = connection
        .query_row(
            "SELECT COUNT(*), allocation_kind, allocation_state,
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
                ))
            },
        )
        .unwrap();
    assert_eq!(allocation, (1, "platform".into(), "ready".into(), 0, 0, 0));
    let marker: i64 = connection
        .query_row("SELECT COUNT(*) FROM current_wal_marker", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(marker, 1, "migration lost the WAL-only committed state");
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert!(matches!(
        journal_mode.as_str(),
        "delete" | "truncate" | "persist"
    ));
    drop(connection);
    drop(SqliteStore::open_platform_history_read_only(&target).unwrap());

    assert_eq!(std::fs::read(&victim).unwrap(), b"victim-bytes");
    assert_eq!(
        std::fs::metadata(&victim).unwrap().permissions().mode(),
        victim_mode
    );
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"unrelated");
    assert_eq!(std::fs::read_link(&alias).unwrap(), replacement);
    assert!(
        std::fs::read_dir(history_attempt_lock_dir(&target))
            .unwrap()
            .next()
            .is_none(),
        "empty fixture left an attempt-lock artifact"
    );
    assert!(
        refusal_state_snapshot(&target, &[directory.path()])
            .parent_proof_residue
            .is_empty(),
        "parent-proof residue survived public migration"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn untagged_wal_crash_process_helper() {
    let Some(path) = std::env::var_os("A2A_BRIDGE_TEST_UNTAGGED_WAL_CRASH_PATH") else {
        return;
    };
    let store = SqliteStore::open(std::path::Path::new(&path)).unwrap();
    let connection = store.conn.lock().unwrap();
    connection
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE crash_wal_marker(value INTEGER NOT NULL);
                 INSERT INTO crash_wal_marker VALUES(1);",
        )
        .unwrap();
    unsafe { libc::_exit(17) };
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn public_platform_writer_recovers_untagged_crash_residue_wal_and_shm() {
    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("crash-residue.sqlite");
    run_bounded_crash_fixture(
        "sqlite::r2f0a_history_tests::untagged_wal_crash_process_helper",
        "A2A_BRIDGE_TEST_UNTAGGED_WAL_CRASH_PATH",
        &path,
        "untagged WAL crash fixture",
    );
    let canonical = canonical_fixture_path(&path);
    for suffix in ["-wal", "-shm"] {
        let sidecar = with_suffix(&canonical, suffix);
        let metadata = std::fs::symlink_metadata(&sidecar).unwrap();
        assert!(
            metadata.file_type().is_file(),
            "crash sidecar is not regular"
        );
    }

    let before = refusal_state_snapshot(&canonical, &[directory.path()]);
    let (_control, reached, proceed) = arm_platform_open_after_initial_probe(&canonical);
    let opener_path = canonical.clone();
    let opener = std::thread::spawn(move || SqliteStore::open_history(&opener_path));
    reached
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("public opener did not inspect crash-residue WAL");
    assert_sqlite_inspection_effects_only(&before, &canonical, &[directory.path()]);
    proceed.send(()).unwrap();
    drop(
        opener
            .join()
            .unwrap()
            .expect("public opener did not recover and migrate crash-residue WAL"),
    );

    validate_history_allocation_path(&canonical, HistoryAllocationKind::Platform, false).unwrap();
    let connection = rusqlite::Connection::open(&canonical).unwrap();
    let marker: i64 = connection
        .query_row("SELECT COUNT(*) FROM crash_wal_marker", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(marker, 1);
    let allocation: (String, String, i64, i64, i64) = connection
        .query_row(
            "SELECT allocation_kind, allocation_state, charged_bytes, slots_used, terminal_rows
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
        .unwrap();
    assert_eq!(allocation, ("platform".into(), "ready".into(), 0, 0, 0));
    assert!(refusal_state_snapshot(&canonical, &[directory.path()])
        .parent_proof_residue
        .is_empty());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn canonical_probe_preserves_rollback_wrong_kind_and_corruption_precedence() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::symlink;

    fn fixture(case: &str) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        let replacement = directory.path().join("replacement");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&replacement).unwrap();
        let alias = directory.path().join("alias");
        symlink(&original, &alias).unwrap();
        let supplied = alias.join("history.sqlite");
        drop(SqliteStore::open_shared_history(&supplied).unwrap());
        let target = replacement.join("history.sqlite");
        match case {
            "platform" | "corrupt-platform" => {
                drop(SqliteStore::open_platform_history(&target).unwrap());
                if case == "corrupt-platform" {
                    let connection = rusqlite::Connection::open(&target).unwrap();
                    connection
                        .execute_batch("PRAGMA ignore_check_constraints=ON;")
                        .unwrap();
                    connection
                        .execute(
                            "UPDATE workflow_history_allocation SET charged_bytes=1
                                 WHERE singleton=1",
                            [],
                        )
                        .unwrap();
                }
            }
            _ => unreachable!(),
        }
        (directory, supplied, replacement)
    }

    for (case, reason) in [
        ("platform", R::Migration),
        ("corrupt-platform", R::Corruption),
    ] {
        let (directory, supplied, replacement) = fixture(case);
        let target = replacement.join("history.sqlite");
        let (_guard, reached, proceed) = arm_history_prevalidation_pause(&supplied);
        let candidate = supplied.clone();
        let opener = std::thread::spawn(move || {
            prevalidate_tagged_history_path(
                &candidate,
                Some(HistoryAllocationKind::Configured),
                false,
            )
        });
        reached.recv_timeout(HISTORY_TEST_HOOK_TIMEOUT).unwrap();
        std::fs::remove_file(supplied.parent().unwrap()).unwrap();
        symlink(&replacement, supplied.parent().unwrap()).unwrap();
        let before = refusal_state_snapshot(&target, &[directory.path()]);
        assert!(before.parent_proof_residue.is_empty());
        proceed.send(()).unwrap();
        assert_plain_error(opener.join().unwrap().unwrap_err(), reason);
        assert_refusal_state_unchanged(&before, &target, &[directory.path()]);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn configured_wal_wrong_kind_inspection_uses_current_state_and_only_sqlite_sidecars() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    let closed_directory = tempfile::tempdir().unwrap();
    let closed = closed_directory.path().join("configured-closed.sqlite");
    drop(SqliteStore::open(&closed).unwrap());
    drop(SqliteStore::open_shared_history(&closed).unwrap());
    let closed = canonical_fixture_path(&closed);
    assert!(
        !with_suffix(&closed, "-wal").exists() && !with_suffix(&closed, "-shm").exists(),
        "closed checkpointed WAL fixture retained sidecars"
    );
    let closed_before = refusal_state_snapshot(&closed, &[closed_directory.path()]);
    assert_plain_error(
        SqliteStore::open_platform_history(&closed).err().unwrap(),
        R::Migration,
    );
    assert_sqlite_inspection_effects_only(&closed_before, &closed, &[closed_directory.path()]);

    let live_directory = tempfile::tempdir().unwrap();
    let live = live_directory.path().join("configured-live.sqlite");
    drop(SqliteStore::open(&live).unwrap());
    drop(SqliteStore::open_shared_history(&live).unwrap());
    let live = canonical_fixture_path(&live);
    let reader = rusqlite::Connection::open(&live).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row(
            "SELECT charged_bytes FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let writer = rusqlite::Connection::open(&live).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE IF NOT EXISTS current_wal_marker(value INTEGER);
                 INSERT INTO current_wal_marker VALUES(1);",
        )
        .unwrap();
    assert!(
        std::fs::metadata(with_suffix(&live, "-wal"))
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false),
        "live fixture did not retain committed WAL state"
    );
    let live_before = refusal_state_snapshot(&live, &[live_directory.path()]);
    assert_plain_error(
        SqliteStore::open_platform_history(&live).err().unwrap(),
        R::Migration,
    );
    assert_sqlite_inspection_effects_only(&live_before, &live, &[live_directory.path()]);

    writer
        .execute_batch("PRAGMA ignore_check_constraints=ON;")
        .unwrap();
    writer
        .execute(
            "UPDATE workflow_history_allocation SET charged_bytes=1 WHERE singleton=1",
            [],
        )
        .unwrap();
    let stale_main = live_directory.path().join("stale-main.sqlite");
    std::fs::copy(&live, &stale_main).unwrap();
    let stale_charge: i64 = rusqlite::Connection::open(&stale_main)
        .unwrap()
        .query_row(
            "SELECT charged_bytes FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stale_charge, 0,
        "the corrupt value must exist only in the live WAL for this control"
    );
    let corrupt_before = refusal_state_snapshot(&live, &[live_directory.path()]);
    assert_plain_error(
        SqliteStore::open_platform_history(&live).err().unwrap(),
        R::Corruption,
    );
    assert_sqlite_inspection_effects_only(&corrupt_before, &live, &[live_directory.path()]);
    reader.execute_batch("ROLLBACK").unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn history_parent_open_file_retries_interrupts_and_create_enoent() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let database = canonical_fixture_path(&directory.path().join("history.sqlite"));
    let parent = HistoryParent::prove(&database).unwrap();

    let mut interrupted_path = database.as_os_str().to_os_string();
    interrupted_path.push(".interrupted");
    let interrupted_path = std::path::PathBuf::from(interrupted_path);
    let (_guard, _) = arm_history_file_open_control(
        &interrupted_path,
        &[
            (HistoryFileOpenState::Existing, libc::EINTR),
            (HistoryFileOpenState::ExclusiveCreate, libc::EINTR),
        ],
        &[],
    );
    drop(
        parent
            .open_file(".interrupted", true, R::Open, R::ReadOnlyDatabase)
            .unwrap(),
    );
    let (observations, actual_syscalls) = history_file_open_observations(&interrupted_path);
    assert_eq!(observations.len(), 4);
    assert_eq!(actual_syscalls, 2);
    assert_eq!(observations[0].state, HistoryFileOpenState::Existing);
    assert_eq!(
        observations[0].outcome,
        HistoryFileOpenObservedOutcome::Errno(libc::EINTR)
    );
    assert_eq!(observations[1].ordinal, 2);
    assert_eq!(observations[2].state, HistoryFileOpenState::ExclusiveCreate);
    assert_eq!(
        observations[2].outcome,
        HistoryFileOpenObservedOutcome::Errno(libc::EINTR)
    );
    assert_eq!(observations[3].ordinal, 4);

    let mut restart_path = database.as_os_str().to_os_string();
    restart_path.push(".restart");
    let restart_path = std::path::PathBuf::from(restart_path);
    let (_guard, _) = arm_history_file_open_control(
        &restart_path,
        &[(HistoryFileOpenState::ExclusiveCreate, libc::ENOENT)],
        &[],
    );
    drop(
        parent
            .open_file(".restart", true, R::Open, R::ReadOnlyDatabase)
            .unwrap(),
    );
    let (observations, actual_syscalls) = history_file_open_observations(&restart_path);
    assert_eq!(observations.len(), 4);
    assert_eq!(actual_syscalls, 3);
    assert_eq!(
        observations[1].outcome,
        HistoryFileOpenObservedOutcome::Errno(libc::ENOENT)
    );
    assert_eq!(observations[2].state, HistoryFileOpenState::Existing);
    assert_eq!(observations[3].state, HistoryFileOpenState::ExclusiveCreate);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn history_parent_open_file_bounds_churn_and_preserves_error_sides() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let database = canonical_fixture_path(&directory.path().join("history.sqlite"));
    let parent = HistoryParent::prove(&database).unwrap();

    let mut churn_path = database.as_os_str().to_os_string();
    churn_path.push(".churn");
    let churn_path = std::path::PathBuf::from(churn_path);
    let mut churn = Vec::new();
    for _ in 0..8 {
        churn.push((HistoryFileOpenState::Existing, libc::ENOENT));
        churn.push((HistoryFileOpenState::ExclusiveCreate, libc::EEXIST));
    }
    let (_guard, _) = arm_history_file_open_control(&churn_path, &churn, &[]);
    let before = refusal_state_snapshot(&database, &[directory.path()]);
    assert!(before.parent_proof_residue.is_empty());
    assert_plain_error(
        parent
            .open_file(".churn", true, R::AdvisoryLockIo, R::ReadOnlyLock)
            .unwrap_err(),
        R::AdvisoryLockIo,
    );
    let (observations, actual_syscalls) = history_file_open_observations(&churn_path);
    assert_eq!(observations.len(), HISTORY_FILE_OPEN_ATTEMPTS);
    assert_eq!(
        observations.last().unwrap().ordinal,
        HISTORY_FILE_OPEN_ATTEMPTS
    );
    assert_eq!(actual_syscalls, 0);
    assert!(!churn_path.exists());
    assert_refusal_state_unchanged(&before, &database, &[directory.path()]);

    let mut absent_path = database.as_os_str().to_os_string();
    absent_path.push(".absent");
    let absent_path = std::path::PathBuf::from(absent_path);
    let (_guard, _) = arm_history_file_open_control(&absent_path, &[], &[]);
    let before = refusal_state_snapshot(&database, &[directory.path()]);
    assert!(before.parent_proof_residue.is_empty());
    assert_plain_error(
        parent
            .open_file(".absent", false, R::Open, R::ReadOnlyDatabase)
            .unwrap_err(),
        R::Open,
    );
    assert_eq!(history_file_open_observations(&absent_path).0.len(), 1);
    assert_refusal_state_unchanged(&before, &database, &[directory.path()]);

    for errno in [libc::EACCES, libc::EROFS] {
        let suffix = format!(".existing-permission-{errno}");
        let mut path = database.as_os_str().to_os_string();
        path.push(&suffix);
        let path = std::path::PathBuf::from(path);
        let (_guard, _) =
            arm_history_file_open_control(&path, &[(HistoryFileOpenState::Existing, errno)], &[]);
        let before = refusal_state_snapshot(&database, &[directory.path()]);
        assert!(before.parent_proof_residue.is_empty());
        assert_plain_error(
            parent
                .open_file(&suffix, true, R::Open, R::ReadOnlyDatabase)
                .unwrap_err(),
            R::ReadOnlyDatabase,
        );
        assert_refusal_state_unchanged(&before, &database, &[directory.path()]);

        let suffix = format!(".create-permission-{errno}");
        let mut path = database.as_os_str().to_os_string();
        path.push(&suffix);
        let path = std::path::PathBuf::from(path);
        let (_guard, _) = arm_history_file_open_control(
            &path,
            &[
                (HistoryFileOpenState::Existing, libc::ENOENT),
                (HistoryFileOpenState::ExclusiveCreate, errno),
            ],
            &[],
        );
        let before = refusal_state_snapshot(&database, &[directory.path()]);
        assert!(before.parent_proof_residue.is_empty());
        assert_plain_error(
            parent
                .open_file(&suffix, true, R::Open, R::ReadOnlyDatabase)
                .unwrap_err(),
            R::ReadOnlyParent,
        );
        assert_refusal_state_unchanged(&before, &database, &[directory.path()]);
    }

    let mut blocked_path = database.as_os_str().to_os_string();
    blocked_path.push(".blocked");
    let blocked_path = std::path::PathBuf::from(blocked_path);
    let (_guard, _) = arm_history_file_open_control(
        &blocked_path,
        &[(HistoryFileOpenState::Existing, libc::EWOULDBLOCK)],
        &[],
    );
    let before = refusal_state_snapshot(&database, &[directory.path()]);
    assert!(before.parent_proof_residue.is_empty());
    assert_plain_error(
        parent
            .open_file(".blocked", true, R::Open, R::ReadOnlyDatabase)
            .unwrap_err(),
        R::Locked,
    );
    assert_refusal_state_unchanged(&before, &database, &[directory.path()]);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn history_parent_open_file_refuses_validation_races_without_retry_or_cleanup() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    for (case, reopen) in [
        ("symlink", false),
        ("hard-link", false),
        ("fifo", true),
        ("directory", true),
        ("replacement", true),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let database = canonical_fixture_path(&directory.path().join("history.sqlite"));
        let parent = HistoryParent::prove(&database).unwrap();
        let suffix = format!(".{case}");
        let mut child = database.as_os_str().to_os_string();
        child.push(&suffix);
        let child = std::path::PathBuf::from(child);
        let victim = directory.path().join("victim");
        std::fs::write(&victim, b"victim-bytes").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o640)).unwrap();
        let victim_mode = std::fs::symlink_metadata(&victim)
            .unwrap()
            .permissions()
            .mode();
        if reopen {
            std::fs::write(&child, b"existing-entry").unwrap();
        }
        let injections = reopen.then_some([
            (HistoryFileOpenState::Existing, libc::ENOENT),
            (HistoryFileOpenState::ExclusiveCreate, libc::EEXIST),
        ]);
        let (_guard, (mut reached, proceed)) = arm_history_file_open_control(
            &child,
            injections.as_ref().map_or(&[], |values| values.as_slice()),
            &[HistoryFileOpenPausePoint::BeforeFdValidation],
        );
        let opener = std::thread::spawn(move || {
            parent.open_file(&suffix, true, R::Open, R::ReadOnlyDatabase)
        });
        reached
            .remove(0)
            .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
            .expect("open did not reach fd validation");
        std::fs::remove_file(&child).unwrap();
        match case {
            "symlink" => symlink(&victim, &child).unwrap(),
            "hard-link" => std::fs::hard_link(&victim, &child).unwrap(),
            "fifo" => {
                let name = std::ffi::CString::new(child.as_os_str().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            }
            "directory" => std::fs::create_dir(&child).unwrap(),
            "replacement" => std::fs::write(&child, b"replacement-bytes").unwrap(),
            _ => unreachable!(),
        }
        let child_link = (case == "symlink").then(|| std::fs::read_link(&child).unwrap());
        let before = refusal_state_snapshot(&database, &[directory.path()]);
        assert!(before.parent_proof_residue.is_empty());
        proceed[0].send(()).unwrap();
        assert_plain_error(opener.join().unwrap().unwrap_err(), R::Open);
        assert_refusal_state_unchanged(&before, &database, &[directory.path()]);
        assert_eq!(std::fs::read(&victim).unwrap(), b"victim-bytes");
        assert_eq!(
            std::fs::symlink_metadata(&victim)
                .unwrap()
                .permissions()
                .mode(),
            victim_mode
        );
        if let Some(child_link) = child_link {
            assert_eq!(std::fs::read_link(&child).unwrap(), child_link);
        }
        let (observations, _) = history_file_open_observations(&child);
        assert_eq!(
            observations.len(),
            if reopen { 3 } else { 2 },
            "validation failure cannot retry open"
        );
        assert!(
            child.exists(),
            "validation failure cannot clean up the raced entry"
        );
    }

    let directory = tempfile::tempdir().unwrap();
    let database = canonical_fixture_path(&directory.path().join("history.sqlite"));
    let parent = HistoryParent::prove(&database).unwrap();
    let mut child = database.as_os_str().to_os_string();
    child.push(".unlinked");
    let child = std::path::PathBuf::from(child);
    let (_guard, (mut reached, proceed)) =
        arm_history_file_open_control(&child, &[], &[HistoryFileOpenPausePoint::AfterFdValidation]);
    let opener = std::thread::spawn(move || {
        parent.open_file(".unlinked", true, R::Open, R::ReadOnlyDatabase)
    });
    reached
        .remove(0)
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("open did not finish fd validation");
    std::fs::remove_file(&child).unwrap();
    let before = refusal_state_snapshot(&database, &[directory.path()]);
    assert!(before.parent_proof_residue.is_empty());
    proceed[0].send(()).unwrap();
    assert_plain_error(opener.join().unwrap().unwrap_err(), R::Open);
    assert_refusal_state_unchanged(&before, &database, &[directory.path()]);
    assert!(!child.exists());
    assert_eq!(history_file_open_observations(&child).0.len(), 2);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn history_openers_reject_final_database_symlink_below_symlinked_ancestor() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    fn directory_entries(path: &std::path::Path) -> Vec<std::ffi::OsString> {
        let mut entries = std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        entries
    }

    let directory = tempfile::tempdir().unwrap();
    let real_parent = directory.path().join("real-final-alias");
    std::fs::create_dir(&real_parent).unwrap();
    let alias_parent = directory.path().join("final-ancestor-alias");
    symlink(&real_parent, &alias_parent).unwrap();
    let victim = directory.path().join("victim.bin");
    std::fs::write(&victim, b"opaque-victim-bytes").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o640)).unwrap();
    let supplied = alias_parent.join("history.sqlite");
    let canonical_final = real_parent.join("history.sqlite");
    symlink(&victim, &canonical_final).unwrap();

    let root_entries = directory_entries(directory.path());
    let parent_entries = directory_entries(&real_parent);
    let victim_mode = std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777;
    let final_target = std::fs::read_link(&canonical_final).unwrap();

    for error in [
        SqliteStore::open(&supplied).err().unwrap(),
        SqliteStore::open_shared_history(&supplied).err().unwrap(),
        SqliteStore::open_platform_history(&supplied).err().unwrap(),
        SqliteStore::open_history(&supplied).err().unwrap(),
        selected_history(supplied.clone())
            .open_lifetime()
            .err()
            .unwrap(),
        selected_history(supplied.clone())
            .open_concurrent()
            .err()
            .unwrap(),
        SqliteStore::open_history_read_only(&supplied)
            .err()
            .unwrap(),
        SqliteStore::open_configured_history_read_only(&supplied)
            .err()
            .unwrap(),
        SqliteStore::open_platform_history_read_only(&supplied)
            .err()
            .unwrap(),
        SqliteStore::open_history_admin(&supplied).err().unwrap(),
        SqliteStore::open_configured_history_admin(&supplied)
            .err()
            .unwrap(),
        SqliteStore::open_platform_history_admin(&supplied)
            .err()
            .unwrap(),
    ] {
        assert_plain_error(error, R::Open);
    }

    assert_eq!(std::fs::read(&victim).unwrap(), b"opaque-victim-bytes");
    assert_eq!(
        std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
        victim_mode
    );
    assert_eq!(std::fs::read_link(&canonical_final).unwrap(), final_target);
    assert_eq!(directory_entries(directory.path()), root_entries);
    assert_eq!(directory_entries(&real_parent), parent_entries);
}

#[cfg(unix)]
#[test]
fn history_openers_reject_database_and_lock_aliases_without_victim_mutation() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    fn make_fifo(path: &std::path::Path) {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    fn with_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut value = path.as_os_str().to_os_string();
        value.push(suffix);
        value.into()
    }

    fn assert_open_refuses(path: &std::path::Path) {
        for error in [
            SqliteStore::open_shared_history(path).err().unwrap(),
            SqliteStore::open_configured_history_read_only(path)
                .err()
                .unwrap(),
            SqliteStore::open_configured_history_admin(path)
                .err()
                .unwrap(),
            SqliteStore::open_history(path).err().unwrap(),
        ] {
            assert_eq!(
                error.reason,
                bridge_core::workflow_history::LedgerUnavailableReason::Open
            );
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let victim = directory.path().join("victim");
    std::fs::write(&victim, b"unchanged").unwrap();

    let db_symlink = directory.path().join("db-symlink.sqlite");
    symlink(&victim, &db_symlink).unwrap();
    assert_eq!(
        SqliteStore::open_shared_history(&db_symlink)
            .err()
            .unwrap()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Open
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"unchanged");

    let lock_db = directory.path().join("lock-symlink.sqlite");
    symlink(&victim, history_schema_lock_path(&lock_db)).unwrap();
    assert_eq!(
        SqliteStore::open_shared_history(&lock_db)
            .err()
            .unwrap()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Open
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"unchanged");

    let original = directory.path().join("original.sqlite");
    drop(SqliteStore::open_shared_history(&original).unwrap());
    let hard_link = directory.path().join("hard-link.sqlite");
    std::fs::hard_link(&original, &hard_link).unwrap();
    assert_eq!(
        SqliteStore::open_shared_history(&hard_link)
            .err()
            .unwrap()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Open
    );

    let db_directory = directory.path().join("db-directory.sqlite");
    std::fs::create_dir(&db_directory).unwrap();
    assert_open_refuses(&db_directory);
    let db_fifo = directory.path().join("db-fifo.sqlite");
    make_fifo(&db_fifo);
    assert_open_refuses(&db_fifo);

    let lock_hard_db = directory.path().join("lock-hard.sqlite");
    std::fs::hard_link(&victim, history_schema_lock_path(&lock_hard_db)).unwrap();
    assert_open_refuses(&lock_hard_db);
    let lock_directory_db = directory.path().join("lock-directory.sqlite");
    std::fs::create_dir(history_schema_lock_path(&lock_directory_db)).unwrap();
    assert_open_refuses(&lock_directory_db);
    let lock_fifo_db = directory.path().join("lock-fifo.sqlite");
    make_fifo(&history_schema_lock_path(&lock_fifo_db));
    assert_open_refuses(&lock_fifo_db);

    let sidecar_symlink_db = directory.path().join("sidecar-symlink.sqlite");
    symlink(&victim, with_suffix(&sidecar_symlink_db, "-wal")).unwrap();
    assert_open_refuses(&sidecar_symlink_db);
    let sidecar_hard_db = directory.path().join("sidecar-hard.sqlite");
    std::fs::hard_link(&victim, with_suffix(&sidecar_hard_db, "-wal")).unwrap();
    assert_open_refuses(&sidecar_hard_db);
    let sidecar_directory_db = directory.path().join("sidecar-directory.sqlite");
    std::fs::create_dir(with_suffix(&sidecar_directory_db, "-wal")).unwrap();
    assert_open_refuses(&sidecar_directory_db);
    let sidecar_fifo_db = directory.path().join("sidecar-fifo.sqlite");
    make_fifo(&with_suffix(&sidecar_fifo_db, "-wal"));
    assert_open_refuses(&sidecar_fifo_db);

    let attempt_dir_alias_db = directory.path().join("attempt-dir-alias.sqlite");
    symlink(&victim, history_attempt_lock_dir(&attempt_dir_alias_db)).unwrap();
    assert_eq!(
        SqliteStore::open_history(&attempt_dir_alias_db)
            .err()
            .unwrap()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Open
    );
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        b"unchanged",
        "no alias or special-file refusal may mutate its target"
    );
}

fn create_pre_history_task_store_fixture_with_task_id(
    path: &std::path::Path,
    task_id_definition: &str,
    include_legacy_rows: bool,
) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut schema_and_rows = "CREATE TABLE sessions (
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
                 __TASK_ID_DEFINITION__,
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
             INSERT INTO tasks(
                 id, workflow, status, result, created_ms, updated_ms, input,
                 last_event_seq, terminal_seq, journal_complete_from_birth
             ) VALUES(
                 'legacy-task', 'legacy-workflow', 'completed', 'legacy-result',
                 100, 200, 'legacy-input', 2, 2, 1
             );
             INSERT INTO sessions(task_id, session_id, created_at)
                 VALUES('legacy-task', 'legacy-session', 100);
             INSERT INTO task_node_checkpoints(
                 task_id, node_id, output, ok, ts, usage_json, seq
             ) VALUES(
                 'legacy-task', 'legacy-node', 'legacy-output', 1, 150, NULL, 1
             );
             INSERT INTO task_node_starts(task_id, node_id, seq, ts)
                 VALUES('legacy-task', 'legacy-node', 1, 125);
             INSERT INTO task_journal(task_id, seq, event_json)
                 VALUES('legacy-task', 2, '{\"legacy\":true}');
             INSERT INTO turn_log(turn_id, session_id, task_id, attempt, agent)
                 VALUES('legacy-turn', 'legacy-session', 'legacy-task', 1, 'codex');"
        .replace("__TASK_ID_DEFINITION__", task_id_definition);
    if !include_legacy_rows {
        schema_and_rows.truncate(
            schema_and_rows
                .find("INSERT INTO tasks(")
                .expect("fixture schema must precede its rows"),
        );
    }
    conn.execute_batch(&schema_and_rows).unwrap();
}

fn create_pre_history_task_store_fixture(path: &std::path::Path) {
    create_pre_history_task_store_fixture_with_task_id(path, "id TEXT PRIMARY KEY", true);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn create_tagged_v021_task_store_fixture(path: &std::path::Path) {
    create_pre_history_task_store_fixture(path);
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "DROP INDEX idx_tasks_artifact_retention;
             DROP INDEX idx_turn_log_retention;
             DROP TABLE harvest_sanitization_decisions_v1;
             DROP TABLE harvest_raw_records_v1;
             ALTER TABLE tasks DROP COLUMN last_artifact_ms;
             ALTER TABLE tasks DROP COLUMN artifacts_purged_at;
             ALTER TABLE turn_log DROP COLUMN usage_finalized_ms;
             ALTER TABLE turn_log DROP COLUMN usage_finalization_kind;",
    )
    .unwrap();
}

fn create_reordered_pre_history_task_store_fixture(
    path: &std::path::Path,
    profile: PreHistoryTaskStoreProfile,
) {
    let reordered = SERVED_V021_PRE_HISTORY_SCHEMA_DDL.replacen(
        "        session_id TEXT,\n        pending_request_id TEXT,",
        "        pending_request_id TEXT,\n        session_id TEXT,",
        1,
    );
    assert_ne!(reordered, SERVED_V021_PRE_HISTORY_SCHEMA_DDL);
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(&reordered).unwrap();
    if matches!(profile, PreHistoryTaskStoreProfile::TaggedV021) {
        conn.execute_batch(TAGGED_V021_PROFILE_DOWNGRADE_DDL)
            .unwrap();
    }
}

#[test]
fn configured_writer_migrates_pre_history_task_store_without_data_loss() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("v0.2.1-task-store.sqlite");
    create_pre_history_task_store_fixture(&path);

    drop(SqliteStore::open_shared_history(&path).unwrap());

    let conn = rusqlite::Connection::open(&path).unwrap();
    let task: (String, String, String, String, i64, i64) = conn
        .query_row(
            "SELECT workflow, status, result, input, last_event_seq, terminal_seq
                 FROM tasks WHERE id='legacy-task'",
            [],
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
        .unwrap();
    assert_eq!(
        task,
        (
            "legacy-workflow".into(),
            "completed".into(),
            "legacy-result".into(),
            "legacy-input".into(),
            2,
            2,
        )
    );
    let legacy_rows: (i64, i64, i64, i64, i64) = conn
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM sessions WHERE task_id='legacy-task'),
                     (SELECT COUNT(*) FROM task_node_checkpoints WHERE task_id='legacy-task'),
                     (SELECT COUNT(*) FROM task_node_starts WHERE task_id='legacy-task'),
                     (SELECT COUNT(*) FROM task_journal WHERE task_id='legacy-task'),
                     (SELECT COUNT(*) FROM turn_log WHERE task_id='legacy-task')",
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
        .unwrap();
    assert_eq!(legacy_rows, (1, 1, 1, 1, 1));
    let allocation: (String, String, i64, i64, i64) = conn
        .query_row(
            "SELECT allocation_kind, allocation_state, charged_bytes,
                        slots_used, terminal_rows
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
        .unwrap();
    assert_eq!(allocation, ("configured".into(), "ready".into(), 0, 0, 0));
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[test]
fn configured_writer_additively_migrates_r2f0a_attachment_columns() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("r2f0a-history.sqlite");
    drop(SqliteStore::open_shared_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "ALTER TABLE workflow_history_attachment DROP COLUMN activity_json;
             ALTER TABLE workflow_history_attachment DROP COLUMN activity_overflow;",
    )
    .unwrap();
    drop(conn);

    drop(SqliteStore::open_shared_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let columns = conn
        .prepare("PRAGMA table_info(workflow_history_attachment)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<std::collections::HashSet<_>, _>>()
        .unwrap();
    assert!(columns.contains("activity_json"));
    assert!(columns.contains("activity_overflow"));
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[test]
fn configured_read_only_reports_pre_history_task_store_as_migration_without_writes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("v0.2.1-read-only.sqlite");
    create_pre_history_task_store_fixture(&path);
    let before = std::fs::read(&path).unwrap();

    let error = SqliteStore::open_configured_history_read_only(&path)
        .err()
        .expect("a pre-history task store needs a writable migration");

    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Migration
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn configured_openers_reject_pre_history_store_without_task_primary_key() {
    for read_only in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(if read_only {
            "missing-task-primary-key-read-only.sqlite"
        } else {
            "missing-task-primary-key-writable.sqlite"
        });
        create_pre_history_task_store_fixture_with_task_id(&path, "id TEXT", false);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF;
                 INSERT INTO tasks(id, workflow, status, created_ms, updated_ms, input)
                     VALUES('duplicate-task', 'one', 'working', 1, 1, ''),
                           ('duplicate-task', 'two', 'working', 2, 2, '');",
        )
        .unwrap();
        drop(conn);
        let before = legacy_configured_snapshot(&path);

        let error = if read_only {
            SqliteStore::open_configured_history_read_only(&path).err()
        } else {
            SqliteStore::open_shared_history(&path).err()
        }
        .expect("a predecessor-shaped store without its task primary key must be refused");

        assert_eq!(
            error.reason,
            bridge_core::workflow_history::LedgerUnavailableReason::Corruption
        );
        assert_eq!(legacy_configured_snapshot(&path), before);
    }
}

#[test]
fn configured_openers_classify_missing_pre_history_projection_as_corruption() {
    for read_only in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(if read_only {
            "missing-session-id-read-only.sqlite"
        } else {
            "missing-session-id-writable.sqlite"
        });
        create_pre_history_task_store_fixture(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("ALTER TABLE sessions DROP COLUMN session_id;")
            .unwrap();
        drop(conn);
        let before = legacy_configured_snapshot(&path);

        let error = if read_only {
            SqliteStore::open_configured_history_read_only(&path).err()
        } else {
            SqliteStore::open_shared_history(&path).err()
        }
        .expect("a partial predecessor schema must be refused before projection");

        assert_eq!(
            error.reason,
            bridge_core::workflow_history::LedgerUnavailableReason::Corruption
        );
        assert_eq!(legacy_configured_snapshot(&path), before);
    }
}

#[test]
fn configured_openers_reject_noncanonical_pre_history_schema_metadata() {
    let variants = [
        (
            "declared-type",
            Some(("workflow TEXT NOT NULL", "workflow BLOB NOT NULL")),
            "",
        ),
        (
            "nullability",
            Some(("session_id TEXT,", "session_id TEXT NOT NULL,")),
            "",
        ),
        (
            "default",
            Some((
                "created_at INTEGER NOT NULL DEFAULT 0",
                "created_at INTEGER NOT NULL DEFAULT 1",
            )),
            "",
        ),
        (
            "foreign-key",
            Some((
                "FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE",
                "FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE SET NULL",
            )),
            "",
        ),
        (
            "check",
            Some((
                "CHECK (attempt_id >= 0 AND attempt_id <= 4294967295)",
                "CHECK (attempt_id >= 0)",
            )),
            "",
        ),
        (
            "index",
            None,
            "DROP INDEX idx_tasks_updated;
                 CREATE UNIQUE INDEX idx_tasks_updated ON tasks(status);",
        ),
        (
            "trigger",
            None,
            "CREATE TRIGGER unexpected_task_trigger AFTER INSERT ON tasks
                     BEGIN UPDATE tasks SET updated_ms=updated_ms WHERE id=NEW.id; END;",
        ),
        (
            "generated-column",
            None,
            "ALTER TABLE batch ADD COLUMN generated_status TEXT
                     GENERATED ALWAYS AS (status) VIRTUAL;",
        ),
    ];

    for (variant, replacement, extra_ddl) in variants {
        for read_only in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(format!(
                "{variant}-{}.sqlite",
                if read_only { "ro" } else { "rw" }
            ));
            let schema = match replacement {
                Some((from, to)) => {
                    let replaced = SERVED_V021_PRE_HISTORY_SCHEMA_DDL.replacen(from, to, 1);
                    assert_ne!(replaced, SERVED_V021_PRE_HISTORY_SCHEMA_DDL);
                    replaced
                }
                None => SERVED_V021_PRE_HISTORY_SCHEMA_DDL.to_owned(),
            };
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(&schema).unwrap();
            conn.execute_batch(extra_ddl).unwrap();
            drop(conn);
            let before = legacy_configured_snapshot(&path);

            let error = if read_only {
                SqliteStore::open_configured_history_read_only(&path).err()
            } else {
                SqliteStore::open_shared_history(&path).err()
            }
            .unwrap_or_else(|| panic!("{variant} predecessor variant must be refused"));

            assert_eq!(
                error.reason,
                bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
                "wrong classification for {variant}"
            );
            assert_eq!(
                legacy_configured_snapshot(&path),
                before,
                "{variant} refusal mutated the store"
            );
        }
    }
}

#[test]
fn configured_openers_reject_reordered_columns_in_both_pre_history_profiles() {
    for (profile_name, profile) in [
        ("served", PreHistoryTaskStoreProfile::ServedV021),
        ("tagged", PreHistoryTaskStoreProfile::TaggedV021),
    ] {
        for read_only in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(format!(
                "{profile_name}-reordered-{}.sqlite",
                if read_only { "read-only" } else { "writable" }
            ));
            create_reordered_pre_history_task_store_fixture(&path, profile);
            let before = legacy_configured_snapshot(&path);

            let error = if read_only {
                SqliteStore::open_configured_history_read_only(&path).err()
            } else {
                SqliteStore::open_shared_history(&path).err()
            }
            .unwrap_or_else(|| panic!("{profile_name} reordered-column profile must be refused"));

            assert_eq!(
                error.reason,
                bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
                "wrong classification for {profile_name} reordered-column profile"
            );
            assert_eq!(
                legacy_configured_snapshot(&path),
                before,
                "{profile_name} reordered-column refusal mutated the store"
            );
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn configured_writer_reclassifies_predecessor_inside_migration_transaction() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("raced-predecessor.sqlite");
    create_pre_history_task_store_fixture(&path);
    let canonical_path = canonical_fixture_path(&path);
    let (_control, (mut reached, proceed)) = arm_history_file_open_control(
        &canonical_path,
        &[],
        &[HistoryFileOpenPausePoint::BeforeFdValidation],
    );
    let opener_path = canonical_path.clone();
    let opener = std::thread::spawn(move || SqliteStore::open_shared_history(&opener_path));
    reached
        .remove(0)
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("configured opener did not reach the post-classification file-open pause");

    let writer = rusqlite::Connection::open(&canonical_path).unwrap();
    writer
        .execute_batch("ALTER TABLE sessions DROP COLUMN session_id;")
        .unwrap();
    drop(writer);
    let after_external_write = legacy_configured_snapshot(&canonical_path);
    proceed[0].send(()).unwrap();

    let error = opener
        .join()
        .unwrap()
        .err()
        .expect("transactional adoption must reject schema drift after preliminary admission");
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption
    );
    assert_eq!(
        legacy_configured_snapshot(&canonical_path),
        after_external_write,
        "failed transactional reclassification mutated the raced predecessor"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn platform_writers_reclassify_predecessor_inside_migration_transaction() {
    type HistoryOpener =
        fn(&std::path::Path) -> Result<SqliteStore, bridge_core::workflow_history::LedgerError>;

    for (name, open) in [
        (
            "direct-platform",
            SqliteStore::open_platform_history as HistoryOpener,
        ),
        (
            "selected-platform",
            SqliteStore::open_history as HistoryOpener,
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{name}-raced.sqlite"));
        create_tagged_v021_task_store_fixture(&path);
        let canonical_path = canonical_fixture_path(&path);
        let (_control, (mut reached, proceed)) = arm_history_file_open_control(
            &canonical_path,
            &[],
            &[HistoryFileOpenPausePoint::BeforeFdValidation],
        );
        let opener_path = canonical_path.clone();
        let opener = std::thread::spawn(move || open(&opener_path));
        reached
            .remove(0)
            .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
            .unwrap_or_else(|_| panic!("{name} opener did not reach the database-open pause"));

        let writer = rusqlite::Connection::open(&canonical_path).unwrap();
        writer
            .execute_batch("ALTER TABLE sessions DROP COLUMN session_id;")
            .unwrap();
        drop(writer);
        let after_external_write = legacy_configured_snapshot(&canonical_path);
        proceed[0].send(()).unwrap();

        let error = opener.join().unwrap().err().unwrap_or_else(|| {
            panic!("{name} adoption must reject drift after preliminary admission")
        });
        assert_eq!(
            error.reason,
            bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
            "wrong classification for {name}"
        );
        assert_eq!(
            legacy_configured_snapshot(&canonical_path),
            after_external_write,
            "failed {name} transactional reclassification mutated the database"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn history_writers_reject_unknown_schema_created_after_absence_admission() {
    type HistoryOpener =
        fn(&std::path::Path) -> Result<SqliteStore, bridge_core::workflow_history::LedgerError>;

    for (name, open) in [
        (
            "configured",
            SqliteStore::open_shared_history as HistoryOpener,
        ),
        (
            "direct-platform",
            SqliteStore::open_platform_history as HistoryOpener,
        ),
        (
            "selected-platform",
            SqliteStore::open_history as HistoryOpener,
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("{name}-absent-race.sqlite"));
        let canonical_path = std::fs::canonicalize(directory.path())
            .unwrap()
            .join(format!("{name}-absent-race.sqlite"));
        let (_control, (mut reached, proceed)) = arm_history_file_open_control(
            &canonical_path,
            &[],
            &[HistoryFileOpenPausePoint::BeforeFdValidation],
        );
        let opener_path = path.clone();
        let opener = std::thread::spawn(move || open(&opener_path));
        reached
            .remove(0)
            .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
            .unwrap_or_else(|_| panic!("{name} opener did not reach the new-file pause"));

        let writer = rusqlite::Connection::open(&canonical_path).unwrap();
        writer
            .execute_batch(
                "CREATE TABLE unrelated_payload(
                         id INTEGER PRIMARY KEY,
                         payload TEXT NOT NULL
                     );
                     INSERT INTO unrelated_payload(payload) VALUES('external');",
            )
            .unwrap();
        drop(writer);
        let after_external_write = legacy_configured_snapshot(&canonical_path);
        proceed[0].send(()).unwrap();

        let error = opener.join().unwrap().err().unwrap_or_else(|| {
            panic!("{name} opener adopted a schema created after absence admission")
        });
        assert_eq!(
            error.reason,
            bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
            "wrong classification for {name} new-file race"
        );
        assert_eq!(
            legacy_configured_snapshot(&canonical_path),
            after_external_write,
            "failed {name} absence revalidation mutated the database"
        );
    }
}

#[test]
fn configured_writer_refuses_partial_pre_history_schema_without_database_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("partial-pre-history.sqlite");
    create_pre_history_task_store_fixture(&path);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE attempt_identities (
                 attempt_id TEXT PRIMARY KEY,
                 execution_id TEXT NOT NULL,
                 ordinal INTEGER NOT NULL,
                 task_id TEXT,
                 owner_surface TEXT NOT NULL,
                 history_disposition INTEGER NOT NULL DEFAULT 0,
                 history_unavailable_reason TEXT
             );",
    )
    .unwrap();
    drop(conn);
    let before = std::fs::read(&path).unwrap();

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("a partial history schema cannot be adopted");

    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn configured_writer_refuses_case_variant_pre_history_namespace_objects() {
    for (fixture, ddl) in [
        (
            "case-variant-legacy-table.sqlite",
            "CREATE TABLE Task_Attempt_Identities(
                     task_id TEXT PRIMARY KEY,
                     attempt_id TEXT NOT NULL,
                     execution_id TEXT NOT NULL,
                     ordinal INTEGER NOT NULL
                 );",
        ),
        (
            "case-variant-attachment-view.sqlite",
            "CREATE VIEW Workflow_History_Attachment AS
                     SELECT id AS attempt_id, 1024 AS charged_bytes FROM tasks;",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(fixture);
        create_pre_history_task_store_fixture(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(ddl).unwrap();
        drop(conn);
        let before = legacy_configured_snapshot(&path);

        let error = SqliteStore::open_shared_history(&path)
            .err()
            .expect("a case-variant history namespace object cannot be adopted");

        assert_eq!(
            error.reason,
            bridge_core::workflow_history::LedgerUnavailableReason::Corruption
        );
        assert_eq!(legacy_configured_snapshot(&path), before);
    }
}

#[test]
fn configured_writer_refuses_current_store_with_history_namespace_removed() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("stripped-current-history.sqlite");
    drop(SqliteStore::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE task_attempt_locators;
             DROP TABLE attempt_identities;
             DROP TABLE workflow_attempt_summaries;
             DROP TABLE workflow_history_attachment;
             DROP TABLE workflow_history_rewrite_reserve;",
    )
    .unwrap();
    drop(conn);
    let before = legacy_configured_snapshot(&path);

    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("a stripped current history schema cannot become a predecessor store");

    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption
    );
    assert_eq!(legacy_configured_snapshot(&path), before);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn platform_writer_migrates_tagged_v021_pre_history_task_store() {
    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tagged-v0.2.1-platform.sqlite");
    create_tagged_v021_task_store_fixture(&path);

    drop(SqliteStore::open_platform_history(&path).unwrap());

    let conn = rusqlite::Connection::open(&path).unwrap();
    let allocation: (String, String, i64, i64, i64) = conn
        .query_row(
            "SELECT allocation_kind, allocation_state, charged_bytes,
                        slots_used, terminal_rows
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
        .unwrap();
    assert_eq!(allocation, ("platform".into(), "ready".into(), 0, 0, 0));
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM tasks WHERE id='legacy-task'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1
    );
}

#[test]
fn explicit_configured_stats_reads_legacy_and_admin_migrates_bare_store() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-legacy.sqlite");
    drop(SqliteStore::open(&path).unwrap());

    let bare_error = SqliteStore::open_history_read_only(&path)
        .err()
        .expect("bare untagged selection is ambiguous");
    assert_eq!(
        bare_error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Migration
    );
    drop(SqliteStore::open_configured_history_read_only(&path).unwrap());

    drop(SqliteStore::open_configured_history_admin(&path).unwrap());
    let tagged = SqliteStore::open_history_read_only(&path).unwrap();
    assert_eq!(
        tagged.history_allocation_kind,
        Some(HistoryAllocationKind::Configured)
    );
    assert_eq!(
        SqliteStore::open_platform_history_read_only(&path)
            .err()
            .unwrap()
            .reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Migration
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn platform_opener_reprobes_kind_after_winning_schema_lock() {
    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("opposite-kind-race.sqlite");
    let canonical_path = std::fs::canonicalize(directory.path())
        .unwrap()
        .join("opposite-kind-race.sqlite");
    let (_control, reached, proceed) = arm_platform_open_after_initial_probe(&canonical_path);

    let contender_path = path.clone();
    let contender = std::thread::spawn(move || SqliteStore::open_history(&contender_path));
    reached
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("platform contender did not finish its initial untagged probe");

    drop(SqliteStore::open_shared_history(&path).unwrap());
    proceed.send(()).unwrap();

    let error = contender
        .join()
        .unwrap()
        .err()
        .expect("the stale platform probe must lose to configured metadata");
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Migration
    );
    assert_eq!(
        probe_history_allocation_kind(&canonical_path).unwrap(),
        Some(HistoryAllocationKind::Configured)
    );
    assert!(
        !history_attempt_lock_dir(&canonical_path).exists(),
        "the wrong-kind loser mutated platform-only sidecars after its stale probe"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn platform_initial_probe_hook_timeout_is_typed_bounded_and_cleans_up() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("initial-probe-timeout.sqlite");
    drop(SqliteStore::open(&path).unwrap());
    let canonical = canonical_fixture_path(&path);
    let before = refusal_state_snapshot(&canonical, &[directory.path()]);
    let (control, reached, _proceed) = arm_platform_open_after_initial_probe(&canonical);
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let contender_path = path.clone();
    let contender = std::thread::spawn(move || {
        let _ = result_tx.send(SqliteStore::open_history(&contender_path));
    });
    reached
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT)
        .expect("platform opener did not reach the initial-probe hook");

    let result = match result_rx
        .recv_timeout(HISTORY_TEST_HOOK_TIMEOUT + std::time::Duration::from_secs(1))
    {
        Ok(result) => result,
        Err(error) => {
            drop(control);
            contender.join().unwrap();
            panic!("initial-probe wait was not bounded: {error}");
        }
    };
    contender.join().unwrap();
    assert_plain_error(
        result
            .err()
            .expect("timed-out platform opener unexpectedly succeeded"),
        R::Io,
    );
    assert_sqlite_inspection_effects_only(&before, &canonical, &[directory.path()]);
    assert!(
        !history_kind_lock_path(&canonical).exists()
            && !history_attempt_lock_dir(&canonical).exists(),
        "timed-out initial inspection created bridge-owned migration artifacts"
    );
    drop(control);
    assert!(
        PLATFORM_OPEN_TEST_HOOKS
            .get()
            .unwrap()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .after_initial_probe
            .is_none(),
        "the timed-out one-shot hook poisoned a later test"
    );
}

#[test]
fn explicit_migration_refuses_unknown_untagged_database_without_mutation() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("unknown-untagged.sqlite");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE unrelated_payload(id INTEGER PRIMARY KEY, payload BLOB);
             INSERT INTO unrelated_payload(payload) VALUES(zeroblob(4096));",
    )
    .unwrap();
    drop(conn);
    let before = std::fs::read(&path).unwrap();

    for error in [
        SqliteStore::open_shared_history(&path).err().unwrap(),
        SqliteStore::open_platform_history(&path).err().unwrap(),
    ] {
        assert!(
            matches!(error.reason, R::Corruption | R::Migration),
            "unknown SQLite schemas must be refused as typed migration corruption"
        );
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "read-only legacy validation must precede every writable schema operation"
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let unrelated_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM unrelated_payload", [], |row| {
            row.get(0)
        })
        .unwrap();
    let bridge_tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
                 WHERE name IN (
                     ?1, ?2, ?3
                 )",
            rusqlite::params![
                "workflow_attempt_summaries",
                "workflow_history_allocation",
                "attempt_identities"
            ],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!((unrelated_rows, bridge_tables), (1, 0));
}

#[test]
fn platform_interruption_before_migrating_marker_preserves_legacy_wal_policy() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-pre-marker.sqlite");
    drop(SqliteStore::open(&path).unwrap());
    let canonical_path = std::fs::canonicalize(directory.path())
        .unwrap()
        .join("platform-pre-marker.sqlite");
    let conn = rusqlite::Connection::open(&path).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    drop(conn);

    PLATFORM_OPEN_TEST_HOOKS
        .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
        .lock()
        .unwrap()
        .fail_before_migrating_commit = Some(canonical_path.clone());

    let error = SqliteStore::open_platform_history(&path)
        .err()
        .expect("deterministic interruption must stop before schema mutation");
    assert_eq!(error.reason, R::Io);
    assert_eq!(
        probe_history_allocation_kind(&canonical_path).unwrap(),
        None
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        mode, "wal",
        "journal policy cannot change before platform/migrating is durable"
    );
    drop(conn);

    drop(SqliteStore::open_shared_history(&path).unwrap());
    assert_eq!(
        probe_history_allocation_kind(&canonical_path).unwrap(),
        Some(HistoryAllocationKind::Configured)
    );
}

#[tokio::test]
async fn configured_legacy_read_only_projects_summary_attached_for_get_and_report() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("legacy-read-projection.sqlite");
    let canonical_path = canonical_fixture_path(&path);
    let store = SqliteStore::open(&path).unwrap();
    let row = reservation_with_ids(
        "exec-f1111111111111111111111111111111",
        "attempt-f1111111111111111111111111111111",
    );
    store.reserve(&row).await.unwrap();
    store
        .terminalize(&row.identity.attempt_id, &terminal())
        .await
        .unwrap();
    drop(store);

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "ALTER TABLE attempt_identities
             RENAME COLUMN history_disposition TO summary_attached;",
    )
    .unwrap();
    drop(conn);

    let read_only = SqliteStore::open_configured_history_read_only(&path).unwrap();
    let exact = read_only
        .attempt(&row.identity.attempt_id)
        .await
        .unwrap()
        .unwrap();
    assert!(exact.terminal.is_some());
    let report = read_only.completed_between(0, 3_000).await.unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(
        report[0].reservation.identity.attempt_id,
        row.identity.attempt_id
    );
    assert_eq!(
        probe_history_allocation_kind(&canonical_path).unwrap(),
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tagged_validation_reads_metadata_and_rows_from_one_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("validation-snapshot.sqlite");
    let canonical_path = canonical_fixture_path(&path);
    drop(SqliteStore::open(&path).unwrap());
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let row = reservation_with_ids(
        "exec-f2222222222222222222222222222222",
        "attempt-f2222222222222222222222222222222",
    );
    store.reserve(&row).await.unwrap();

    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let validator_path = canonical_path.clone();
    let validator = std::thread::spawn(move || {
        TAGGED_VALIDATION_SNAPSHOT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(TaggedValidationSnapshotHook {
                reached: reached_tx,
                proceed: proceed_rx,
            });
        });
        validate_history_allocation_path(&validator_path, HistoryAllocationKind::Configured, false)
    });
    reached_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("validator did not reach the post-metadata boundary");

    store
        .terminalize(&row.identity.attempt_id, &terminal())
        .await
        .unwrap();
    proceed_tx.send(()).unwrap();
    validator
        .join()
        .unwrap()
        .expect("concurrent terminalization cannot manufacture corruption");
    validate_history_allocation_path(&canonical_path, HistoryAllocationKind::Configured, false)
        .unwrap();
}

#[tokio::test]
async fn committed_retention_survives_later_replacement_admission_failure() {
    use bridge_core::workflow_history::{
        LedgerUnavailableReason as R, CONFIGURED_SLOT_CHARGE, RETENTION_DAYS,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("retention-admission-boundary.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let old = reservation_with_ids(
        "exec-f3333333333333333333333333333333",
        "attempt-f3333333333333333333333333333333",
    );
    store.reserve(&old).await.unwrap();
    store
        .terminalize(&old.identity.attempt_id, &terminal())
        .await
        .unwrap();

    let mut replacement = followup(&old, "attempt-f4444444444444444444444444444444");
    replacement.started_ms = terminal().completed_ms + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    arm_history_mutation_failpoint(
        &store,
        &replacement.identity.attempt_id,
        HistoryMutationFailpointKind::AdmissionIo,
    );
    assert_eq!(store.reserve(&replacement).await.unwrap_err().reason, R::Io);

    {
        let conn = store.conn.lock().unwrap();
        let state: (i64, i64, i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                         (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                         (SELECT history_disposition FROM attempt_identities WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?2),
                         charged_bytes, slots_used, terminal_rows
                     FROM workflow_history_allocation WHERE singleton=1",
                rusqlite::params![
                    old.identity.attempt_id.as_str(),
                    replacement.identity.attempt_id.as_str()
                ],
                |record| {
                    Ok((
                        record.get(0)?,
                        record.get(1)?,
                        record.get(2)?,
                        record.get(3)?,
                        record.get(4)?,
                        record.get(5)?,
                        record.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(state, (0, 0, 1, 0, 0, 0, 0));
    }

    store.reserve(&replacement).await.unwrap();
    let counters: (i64, i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |record| Ok((record.get(0)?, record.get(1)?, record.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        counters,
        (i64::try_from(CONFIGURED_SLOT_CHARGE).unwrap(), 1, 0)
    );
}

#[test]
fn platform_migration_stays_migrating_until_physical_verification_finishes() {
    let _platform_open_test_serial_guard = PLATFORM_OPEN_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-verify-transition.sqlite");
    let canonical_path = std::fs::canonicalize(directory.path())
        .unwrap()
        .join("platform-verify-transition.sqlite");
    PLATFORM_OPEN_TEST_HOOKS
        .get_or_init(|| Mutex::new(PlatformOpenTestHooks::default()))
        .lock()
        .unwrap()
        .fail_after_physical_verification = Some(canonical_path.clone());

    let error = SqliteStore::open_platform_history(&path)
        .err()
        .expect("the deterministic post-verification interruption must fail opening");
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Io
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    let state: String = conn
        .query_row(
            "SELECT allocation_state FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        state, "migrating",
        "readiness must not become durable before physical verification settles"
    );
    drop(conn);

    drop(SqliteStore::open_platform_history(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let state: String = conn
        .query_row(
            "SELECT allocation_state FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "ready");
}

#[tokio::test]
async fn platform_admin_and_reopen_refuse_tagged_corruption_without_repair() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("platform-tagged-corrupt.sqlite");
    let store = SqliteStore::open_platform_history(&path).unwrap();
    let row = reservation_with_ids(
        "exec-e1111111111111111111111111111111",
        "attempt-e1111111111111111111111111111111",
    );
    store.reserve(&row).await.unwrap();
    drop(store);

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE attempt_identities SET history_disposition=0 WHERE attempt_id=?1",
        rusqlite::params![row.identity.attempt_id.as_str()],
    )
    .unwrap();
    drop(conn);

    let before = allocation_fixture_snapshot(&path);
    let untyped = SqliteStore::open(&path).err().unwrap();
    assert_eq!(
        SqliteStore::open_platform_history(&path)
            .err()
            .expect("normal platform reopen must reject attached-authority corruption")
            .reason,
        R::Corruption
    );
    assert_eq!(
        SqliteStore::open_platform_history_admin(&path)
            .err()
            .expect("platform admin must reject attached-authority corruption")
            .reason,
        R::Corruption
    );
    assert_eq!(untyped.reason, R::Corruption);
    assert_eq!(untyped.sqlite_primary_code, None);
    assert_eq!(untyped.sqlite_extended_code, None);
    assert_eq!(allocation_fixture_snapshot(&path), before);

    let disposition: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT history_disposition FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
            |record| record.get(0),
        )
        .unwrap();
    assert_eq!(
        disposition, 0,
        "neither opener may repair tagged platform corruption"
    );
}

#[tokio::test]
async fn configured_admin_and_reopen_refuse_tagged_corruption_without_repair() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let reopen_path = directory.path().join("configured-reopen-corrupt.sqlite");
    let store = SqliteStore::open_shared_history(&reopen_path).unwrap();
    let row = reservation();
    store.reserve(&row).await.unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(&reopen_path).unwrap();
    conn.execute(
        "UPDATE attempt_identities SET history_disposition=0 WHERE attempt_id=?1",
        rusqlite::params![row.identity.attempt_id.as_str()],
    )
    .unwrap();
    drop(conn);

    let error = SqliteStore::open_shared_history(&reopen_path)
        .err()
        .expect("tagged authority corruption must not be migrated as legacy state");
    assert_eq!(error.reason, R::Corruption);
    let conn = rusqlite::Connection::open(&reopen_path).unwrap();
    let disposition: i64 = conn
        .query_row(
            "SELECT history_disposition FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
            |record| record.get(0),
        )
        .unwrap();
    assert_eq!(
        disposition, 0,
        "failed validation silently repaired authority"
    );
    drop(conn);

    let admin_path = directory.path().join("configured-admin-corrupt.sqlite");
    let store = SqliteStore::open_shared_history(&admin_path).unwrap();
    let row = parent_reservation();
    store.reserve(&row).await.unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(&admin_path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=OFF;
             DELETE FROM workflow_history_attachment;",
    )
    .unwrap();
    drop(conn);

    let error = SqliteStore::open_configured_history_admin(&admin_path)
        .err()
        .expect("tagged admin open must recompute configured invariants");
    assert_eq!(error.reason, R::Corruption);
    let conn = rusqlite::Connection::open(&admin_path).unwrap();
    let attachments: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_history_attachment",
            [],
            |record| record.get(0),
        )
        .unwrap();
    assert_eq!(
        attachments, 0,
        "admin validation silently repaired corruption"
    );

    let locator_path = directory.path().join("configured-locator-corrupt.sqlite");
    let store = SqliteStore::open_shared_history(&locator_path).unwrap();
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    store
        .create_with_attempt_locator(
            &primary_task_record(&task, 1),
            &TaskAttemptLocator {
                identity: identity.clone(),
                telemetry_unavailable: None,
            },
        )
        .await
        .unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(&locator_path).unwrap();
    conn.execute(
        "DELETE FROM attempt_identities WHERE attempt_id=?1",
        rusqlite::params![identity.attempt_id.as_str()],
    )
    .unwrap();
    drop(conn);

    assert_eq!(
        SqliteStore::open_shared_history(&locator_path)
            .err()
            .expect("normal reopen must reject a locator without permanent authority")
            .reason,
        R::Corruption
    );
    assert_eq!(
        SqliteStore::open_configured_history_admin(&locator_path)
            .err()
            .expect("admin must reject a locator without permanent authority")
            .reason,
        R::Corruption
    );
    let identities: i64 = rusqlite::Connection::open(&locator_path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM attempt_identities WHERE attempt_id=?1",
            rusqlite::params![identity.attempt_id.as_str()],
            |record| record.get(0),
        )
        .unwrap();
    assert_eq!(
        identities, 0,
        "tagged open must not recreate missing locator authority"
    );
}

#[tokio::test]
async fn configured_capacity_refusal_atomically_records_unavailable_disposition() {
    use bridge_core::task_store::{TaskAttemptLocator, TaskStore};
    use bridge_core::workflow_history::{
        LedgerUnavailableReason as R, CONFIGURED_SLOT_CHARGE, MAX_CHARGED_BYTES,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-durable-refusal.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    store
        .create_with_attempt_locator(
            &primary_task_record(&task, 1),
            &TaskAttemptLocator {
                identity: identity.clone(),
                telemetry_unavailable: None,
            },
        )
        .await
        .unwrap();

    let production_slots = MAX_CHARGED_BYTES / CONFIGURED_SLOT_CHARGE;
    {
        let mut conn = store.conn.lock().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "WITH RECURSIVE fill(n) AS (
                     VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
                 )
                 INSERT INTO attempt_identities(
                     attempt_id, execution_id, ordinal, owner_surface, history_disposition)
                 SELECT printf('attempt-cap-%021d', n),
                        printf('exec-cap-%024d', n), 0, 'offline', 1
                 FROM fill",
            rusqlite::params![i64::try_from(production_slots).unwrap()],
        )
        .unwrap();
        tx.execute(
            "WITH RECURSIVE fill(n) AS (
                     VALUES(1) UNION ALL SELECT n+1 FROM fill WHERE n<?1
                 )
                 INSERT INTO workflow_attempt_summaries(
                     attempt_id, execution_id, ordinal, workflow, task_class, surface,
                     policy, workload_fingerprint, started_ms, status, prompt_acceptance,
                     pinned, charged_bytes, reservation_json)
                 SELECT printf('attempt-cap-%021d', n),
                        printf('exec-cap-%024d', n), 0, 'fixture', 'fixture', 'offline',
                        'r2f0a', 'shape-fixture', 1, 'active', 'not_dispatched',
                        1, 16384, '{}'
                 FROM fill",
            rusqlite::params![i64::try_from(production_slots).unwrap()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                 SELECT attempt_id, 1024 FROM workflow_attempt_summaries",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE workflow_history_allocation
                 SET charged_bytes=?1, slots_used=?2 WHERE singleton=1",
            rusqlite::params![
                i64::try_from(production_slots * CONFIGURED_SLOT_CHARGE).unwrap(),
                i64::try_from(production_slots).unwrap()
            ],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let mut reservation = reservation();
    reservation.identity = identity.clone();
    reservation.task_id = Some(task.clone());
    reservation.surface = ExecutionSurface::ServedTask;
    assert_eq!(
        store.reserve(&reservation).await.unwrap_err().reason,
        R::CapacityProtected
    );

    {
        let conn = store.conn.lock().unwrap();
        let disposition: (i64, Option<String>, String) = conn
            .query_row(
                "SELECT identity.history_disposition,
                            identity.history_unavailable_reason, locator.locator_json
                     FROM attempt_identities identity
                     JOIN task_attempt_locators locator ON locator.task_id=identity.task_id
                     WHERE identity.attempt_id=?1",
                rusqlite::params![identity.attempt_id.as_str()],
                |record| Ok((record.get(0)?, record.get(1)?, record.get(2)?)),
            )
            .unwrap();
        assert_eq!(disposition.0, 2);
        assert_eq!(disposition.1.as_deref(), Some("capacity_protected"));
        let locator: TaskAttemptLocator = serde_json::from_str(&disposition.2).unwrap();
        assert_eq!(locator.telemetry_unavailable, Some(R::CapacityProtected));
        let leaked: (i64, i64) = conn
            .query_row(
                "SELECT
                         (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1)",
                rusqlite::params![identity.attempt_id.as_str()],
                |record| Ok((record.get(0)?, record.get(1)?)),
            )
            .unwrap();
        assert_eq!(leaked, (0, 0));
    }

    {
        let mut conn = store.conn.lock().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "DELETE FROM workflow_attempt_summaries
                 WHERE attempt_id='attempt-cap-000000000000000000001'",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE workflow_history_allocation
                 SET charged_bytes=charged_bytes-17408, slots_used=slots_used-1
                 WHERE singleton=1",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    drop(store);
    let store = SqliteStore::open_shared_history(&path).unwrap();
    assert_eq!(
        store.reserve(&reservation).await.unwrap_err().reason,
        R::Collision
    );
    let conn = store.conn.lock().unwrap();
    let counters: (i64, i64, i64) = conn
        .query_row(
            "SELECT charged_bytes, slots_used,
                        (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1)
                 FROM workflow_history_allocation WHERE singleton=1",
            rusqlite::params![identity.attempt_id.as_str()],
            |record| Ok((record.get(0)?, record.get(1)?, record.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        counters,
        (
            i64::try_from((production_slots - 1) * CONFIGURED_SLOT_CHARGE).unwrap(),
            i64::try_from(production_slots - 1).unwrap(),
            0,
        )
    );
}

#[tokio::test]
async fn configured_admission_interruption_rolls_back_every_durable_component() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-admission-interruption.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let row = reservation_with_ids(
        "exec-a1111111111111111111111111111111",
        "attempt-a1111111111111111111111111111111",
    );
    arm_history_mutation_failpoint(
        &store,
        &row.identity.attempt_id,
        HistoryMutationFailpointKind::AdmissionIo,
    );

    assert_eq!(store.reserve(&row).await.unwrap_err().reason, R::Io);
    {
        let conn = store.conn.lock().unwrap();
        let state: (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                         (SELECT COUNT(*) FROM attempt_identities WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                         charged_bytes, slots_used
                     FROM workflow_history_allocation WHERE singleton=1",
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
            .unwrap();
        assert_eq!(state, (0, 0, 0, 0, 0));
    }

    drop(store);
    let reopened = SqliteStore::open_shared_history(&path).unwrap();
    reopened.reserve(&row).await.unwrap();
    let counters: (i64, i64) = reopened
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |record| Ok((record.get(0)?, record.get(1)?)),
        )
        .unwrap();
    assert_eq!(counters, (17_408, 1));
}

#[tokio::test]
async fn configured_mutation_failpoints_are_isolated_by_store() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let first_directory = tempfile::tempdir().unwrap();
    let first_path = first_directory.path().join("first-configured-store.sqlite");
    let first_store = SqliteStore::open_shared_history(&first_path).unwrap();
    let first = reservation_with_ids(
        "exec-a2111111111111111111111111111111",
        "attempt-a2111111111111111111111111111111",
    );

    let second_directory = tempfile::tempdir().unwrap();
    let second_path = second_directory
        .path()
        .join("second-configured-store.sqlite");
    let second_store = SqliteStore::open_shared_history(&second_path).unwrap();
    let second = reservation_with_ids(
        "exec-a2222222222222222222222222222222",
        "attempt-a2222222222222222222222222222222",
    );

    arm_history_mutation_failpoint(
        &first_store,
        &first.identity.attempt_id,
        HistoryMutationFailpointKind::AdmissionIo,
    );
    arm_history_mutation_failpoint(
        &second_store,
        &second.identity.attempt_id,
        HistoryMutationFailpointKind::AdmissionIo,
    );

    assert_plain_error(first_store.reserve(&first).await.unwrap_err(), R::Io);
    assert_plain_error(second_store.reserve(&second).await.unwrap_err(), R::Io);

    for (store, row) in [(&first_store, &first), (&second_store, &second)] {
        let state: (i64, i64, i64, i64, i64) = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT
                         (SELECT COUNT(*) FROM attempt_identities WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                         charged_bytes, slots_used
                     FROM workflow_history_allocation WHERE singleton=1",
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
            .unwrap();
        assert_eq!(state, (0, 0, 0, 0, 0));
    }

    first_store.reserve(&first).await.unwrap();
    second_store.reserve(&second).await.unwrap();
    for store in [&first_store, &second_store] {
        let counters: (i64, i64) = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT charged_bytes, slots_used
                     FROM workflow_history_allocation WHERE singleton=1",
                [],
                |record| Ok((record.get(0)?, record.get(1)?)),
            )
            .unwrap();
        assert_eq!(counters, (17_408, 1));
    }
}

#[tokio::test]
async fn configured_mutation_failpoint_mismatches_do_not_consume_exact_entry() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-mismatch-control.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let row = reservation_with_ids(
        "exec-a3111111111111111111111111111111",
        "attempt-a3111111111111111111111111111111",
    );
    let other = reservation_with_ids(
        "exec-a3222222222222222222222222222222",
        "attempt-a3222222222222222222222222222222",
    );
    arm_history_mutation_failpoint(
        &store,
        &row.identity.attempt_id,
        HistoryMutationFailpointKind::AdmissionIo,
    );

    let mismatched_path = directory.path().join("another-configured-store.sqlite");
    assert!(history_mutation_failpoint(
        Some(&mismatched_path),
        &row.identity.attempt_id,
        HistoryMutationFailpointKind::AdmissionIo,
    )
    .is_ok());
    assert!(history_mutation_failpoint(
        store.history_path.as_deref(),
        &other.identity.attempt_id,
        HistoryMutationFailpointKind::AdmissionIo,
    )
    .is_ok());
    assert!(history_mutation_failpoint(
        store.history_path.as_deref(),
        &row.identity.attempt_id,
        HistoryMutationFailpointKind::RetentionIo,
    )
    .is_ok());

    assert_plain_error(store.reserve(&row).await.unwrap_err(), R::Io);
    let state: (i64, i64, i64, i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM attempt_identities WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                     charged_bytes, slots_used
                 FROM workflow_history_allocation WHERE singleton=1",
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
        .unwrap();
    assert_eq!(state, (0, 0, 0, 0, 0));

    store.reserve(&row).await.unwrap();
    let counters: (i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |record| Ok((record.get(0)?, record.get(1)?)),
        )
        .unwrap();
    assert_eq!(counters, (17_408, 1));
}

#[test]
fn identical_history_mutation_failpoint_arm_fails_loudly_and_preserves_entry() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-duplicate-arm.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let row = reservation_with_ids(
        "exec-a4111111111111111111111111111111",
        "attempt-a4111111111111111111111111111111",
    );
    arm_history_mutation_failpoint(
        &store,
        &row.identity.attempt_id,
        HistoryMutationFailpointKind::AdmissionIo,
    );

    let duplicate = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        arm_history_mutation_failpoint(
            &store,
            &row.identity.attempt_id,
            HistoryMutationFailpointKind::AdmissionIo,
        );
    }));
    assert!(duplicate.is_err(), "an identical arm must fail loudly");
    assert_plain_error(
        history_mutation_failpoint(
            store.history_path.as_deref(),
            &row.identity.attempt_id,
            HistoryMutationFailpointKind::AdmissionIo,
        )
        .unwrap_err(),
        R::Io,
    );
}

#[tokio::test]
async fn configured_retention_interruption_rolls_back_then_reopens_retryably() {
    use bridge_core::workflow_history::{
        LedgerUnavailableReason as R, CONFIGURED_SLOT_CHARGE, RETENTION_DAYS,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-retention-interruption.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let old = reservation_with_ids(
        "exec-b1111111111111111111111111111111",
        "attempt-b1111111111111111111111111111111",
    );
    store.reserve(&old).await.unwrap();
    store
        .terminalize(&old.identity.attempt_id, &terminal())
        .await
        .unwrap();

    let mut replacement = followup(&old, "attempt-b2222222222222222222222222222222");
    replacement.started_ms = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    arm_history_mutation_failpoint(
        &store,
        &old.identity.attempt_id,
        HistoryMutationFailpointKind::RetentionIo,
    );
    assert_eq!(store.reserve(&replacement).await.unwrap_err().reason, R::Io);

    {
        let conn = store.conn.lock().unwrap();
        let state: (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                         (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                         charged_bytes, slots_used, terminal_rows
                     FROM workflow_history_allocation WHERE singleton=1",
                rusqlite::params![old.identity.attempt_id.as_str()],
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
            .unwrap();
        assert_eq!(state, (1, 1, 17_408, 1, 1));
    }

    drop(store);
    let reopened = SqliteStore::open_shared_history(&path).unwrap();
    reopened.reserve(&replacement).await.unwrap();
    let state: (i64, i64, i64, i64) = reopened
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                     charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            rusqlite::params![old.identity.attempt_id.as_str()],
            |record| {
                Ok((
                    record.get(0)?,
                    record.get(1)?,
                    record.get(2)?,
                    record.get(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        state,
        (0, i64::try_from(CONFIGURED_SLOT_CHARGE).unwrap(), 1, 0,)
    );
}

#[tokio::test]
async fn configured_terminal_sqlite_full_is_io_and_preserves_retry_credit() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-terminal-full.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let row = reservation_with_ids(
        "exec-c1111111111111111111111111111111",
        "attempt-c1111111111111111111111111111111",
    );
    store.reserve(&row).await.unwrap();
    arm_history_mutation_failpoint(
        &store,
        &row.identity.attempt_id,
        HistoryMutationFailpointKind::TerminalSqliteFull,
    );

    let error = store
        .terminalize(&row.identity.attempt_id, &terminal())
        .await
        .unwrap_err();
    assert_eq!(error.reason, R::Io);
    assert_eq!(error.sqlite_primary_code, Some(rusqlite::ffi::SQLITE_FULL));
    assert_eq!(error.sqlite_extended_code, Some(rusqlite::ffi::SQLITE_FULL));
    {
        let conn = store.conn.lock().unwrap();
        let state: (String, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT summary.status,
                            summary.terminal_json IS NULL,
                            allocation.charged_bytes,
                            allocation.slots_used,
                            allocation.terminal_rows
                     FROM workflow_attempt_summaries summary
                     JOIN workflow_history_allocation allocation ON allocation.singleton=1
                     WHERE summary.attempt_id=?1",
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
            .unwrap();
        assert_eq!(state, ("active".to_owned(), 1, 17_408, 1, 0));
    }

    drop(store);
    let reopened = SqliteStore::open_shared_history(&path).unwrap();
    assert_eq!(
        reopened
            .terminalize(&row.identity.attempt_id, &terminal())
            .await
            .unwrap(),
        TerminalWrite::Applied
    );
    let state: (String, i64, i64, i64) = reopened
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT summary.status, allocation.charged_bytes,
                        allocation.slots_used, allocation.terminal_rows
                 FROM workflow_attempt_summaries summary
                 JOIN workflow_history_allocation allocation ON allocation.singleton=1
                 WHERE summary.attempt_id=?1",
            rusqlite::params![row.identity.attempt_id.as_str()],
            |record| {
                Ok((
                    record.get(0)?,
                    record.get(1)?,
                    record.get(2)?,
                    record.get(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(state, ("terminal".to_owned(), 17_408, 1, 1));
}

#[tokio::test]
async fn configured_recovery_commits_one_row_then_resumes_after_interruption() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-recovery-interruption.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let first = reservation_with_ids(
        "exec-d1111111111111111111111111111111",
        "attempt-d1111111111111111111111111111111",
    );
    let second = reservation_with_ids(
        "exec-d2222222222222222222222222222222",
        "attempt-d2222222222222222222222222222222",
    );
    let third = reservation_with_ids(
        "exec-d3333333333333333333333333333333",
        "attempt-d3333333333333333333333333333333",
    );
    for row in [&first, &second, &third] {
        store.reserve(row).await.unwrap();
    }
    arm_history_mutation_failpoint(
        &store,
        &second.identity.attempt_id,
        HistoryMutationFailpointKind::RecoveryIo,
    );

    assert_eq!(
        store.interrupt_active(3_000).await.unwrap_err().reason,
        R::Io
    );
    {
        let conn = store.conn.lock().unwrap();
        let statuses = [&first, &second, &third].map(|row| {
            conn.query_row(
                "SELECT status FROM workflow_attempt_summaries WHERE attempt_id=?1",
                rusqlite::params![row.identity.attempt_id.as_str()],
                |record| record.get::<_, String>(0),
            )
            .unwrap()
        });
        assert_eq!(
            statuses,
            [
                "terminal".to_owned(),
                "active".to_owned(),
                "active".to_owned()
            ]
        );
        let counters: (i64, i64, i64) = conn
            .query_row(
                "SELECT charged_bytes, slots_used, terminal_rows
                     FROM workflow_history_allocation WHERE singleton=1",
                [],
                |record| Ok((record.get(0)?, record.get(1)?, record.get(2)?)),
            )
            .unwrap();
        assert_eq!(counters, (52_224, 3, 1));
    }

    drop(store);
    let reopened = SqliteStore::open_shared_history(&path).unwrap();
    assert_eq!(reopened.interrupt_active(4_000).await.unwrap(), 2);
    let counters: (i64, i64, i64) = reopened
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |record| Ok((record.get(0)?, record.get(1)?, record.get(2)?)),
        )
        .unwrap();
    assert_eq!(counters, (52_224, 3, 3));
}

#[tokio::test]
async fn r2f0a_b3_configured_migration_rolls_back_completely_then_retries() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join("configured-migration-rollback.sqlite");
    let rows = create_legacy_configured_capacity_fixture(&path, true, true);
    let before = legacy_configured_snapshot(&path);
    assert!(before
        .tables
        .iter()
        .all(|table| table.name != "workflow_history_allocation"));
    for observed in [
        "tasks",
        "task_journal",
        "sqliteAudit",
        "workflow_attempt_summaries",
        "workflow_history_attachment",
        "workflow_history_rewrite_reserve",
        "task_attempt_identities",
    ] {
        assert!(before.tables.iter().any(|table| table.name == observed));
    }
    let audit_schema = before
        .schema
        .iter()
        .find(|(_, name, _, _)| name == "sqliteAudit")
        .expect("the allowed literal sqlite prefix table schema must be captured");
    assert_eq!(audit_schema.0, "table");
    assert_eq!(audit_schema.2, "sqliteAudit");
    for declaration in [
        "id INTEGER PRIMARY KEY AUTOINCREMENT",
        "kind TEXT NOT NULL",
        "score REAL NOT NULL",
        "optional_value TEXT",
        "payload BLOB NOT NULL",
    ] {
        assert!(audit_schema.3.contains(declaration));
    }
    let audit_table = before
        .tables
        .iter()
        .find(|table| table.name == "sqliteAudit")
        .expect("the allowed literal sqlite prefix table rows must be captured");
    assert_eq!(
        audit_table.columns,
        ["id", "kind", "score", "optional_value", "payload"]
    );
    assert_eq!(
        audit_table.rows,
        [vec![
            rusqlite::types::Value::Integer(1),
            rusqlite::types::Value::Text("literal-prefix".to_owned()),
            rusqlite::types::Value::Real(1.25),
            rusqlite::types::Value::Null,
            rusqlite::types::Value::Blob(LEGACY_SQLITE_AUDIT_BLOB.to_vec()),
        ]]
    );
    assert!(before
        .schema
        .iter()
        .all(|(_, name, _, _)| !name.starts_with("sqlite_")));
    assert!(before
        .tables
        .iter()
        .all(|table| !table.name.starts_with("sqlite_")));

    let conn = rusqlite::Connection::open(&path).unwrap();
    let sqlite_internal_objects: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='sqlite_sequence'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sqlite_internal_objects, 1);
    let original_audit_blob: Vec<u8> = conn
        .query_row("SELECT payload FROM sqliteAudit WHERE id=1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(original_audit_blob, LEGACY_SQLITE_AUDIT_BLOB);
    let mut changed_audit_blob = original_audit_blob.clone();
    changed_audit_blob[0] ^= 0xff;
    assert_eq!(changed_audit_blob.len(), original_audit_blob.len());
    conn.execute(
        "UPDATE sqliteAudit SET payload=?1 WHERE id=1",
        [&changed_audit_blob],
    )
    .unwrap();
    assert_ne!(legacy_configured_snapshot(&path), before);
    conn.execute(
        "UPDATE sqliteAudit SET payload=?1 WHERE id=1",
        [&original_audit_blob],
    )
    .unwrap();

    let sensitivity_identity = legacy_configured_fixture_identity(4);
    let original: String = conn
        .query_row(
            "SELECT reservation_json FROM workflow_attempt_summaries
                 WHERE attempt_id=?1",
            [sensitivity_identity.attempt_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let changed = original.replace("r2f0a-b3", "r2f0a-c3");
    assert_eq!(changed.len(), original.len());
    conn.execute(
        "UPDATE workflow_attempt_summaries SET reservation_json=?1
             WHERE attempt_id=?2",
        rusqlite::params![&changed, sensitivity_identity.attempt_id.as_str()],
    )
    .unwrap();
    assert_ne!(legacy_configured_snapshot(&path), before);
    conn.execute(
        "UPDATE workflow_attempt_summaries SET reservation_json=?1
             WHERE attempt_id=?2",
        rusqlite::params![&original, sensitivity_identity.attempt_id.as_str()],
    )
    .unwrap();

    let original_rewrite: Vec<u8> = conn
        .query_row(
            "SELECT reserve FROM workflow_history_rewrite_reserve WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original_rewrite, LEGACY_REWRITE_RESERVE);
    let mut changed_rewrite = original_rewrite.clone();
    changed_rewrite[0] ^= 0xff;
    assert_eq!(changed_rewrite.len(), original_rewrite.len());
    conn.execute(
        "UPDATE workflow_history_rewrite_reserve SET reserve=?1 WHERE singleton=1",
        rusqlite::params![&changed_rewrite],
    )
    .unwrap();
    assert_ne!(legacy_configured_snapshot(&path), before);
    conn.execute(
        "UPDATE workflow_history_rewrite_reserve SET reserve=?1 WHERE singleton=1",
        rusqlite::params![&original_rewrite],
    )
    .unwrap();

    let original_terminal_reserve: Vec<u8> = conn
        .query_row(
            "SELECT terminal_reserve FROM workflow_attempt_summaries
                 WHERE attempt_id=?1",
            [sensitivity_identity.attempt_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original_terminal_reserve, LEGACY_TERMINAL_RESERVE);
    let null_terminal_reserves: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_summaries
                 WHERE terminal_reserve IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(null_terminal_reserves > 0);
    let mut changed_terminal_reserve = original_terminal_reserve.clone();
    changed_terminal_reserve[0] ^= 0xff;
    assert_eq!(
        changed_terminal_reserve.len(),
        original_terminal_reserve.len()
    );
    conn.execute(
        "UPDATE workflow_attempt_summaries SET terminal_reserve=?1
             WHERE attempt_id=?2",
        rusqlite::params![
            &changed_terminal_reserve,
            sensitivity_identity.attempt_id.as_str()
        ],
    )
    .unwrap();
    assert_ne!(legacy_configured_snapshot(&path), before);
    conn.execute(
        "UPDATE workflow_attempt_summaries SET terminal_reserve=?1
             WHERE attempt_id=?2",
        rusqlite::params![
            &original_terminal_reserve,
            sensitivity_identity.attempt_id.as_str()
        ],
    )
    .unwrap();

    let original_legacy_execution: String = conn
        .query_row(
            "SELECT execution_id FROM task_attempt_identities WHERE task_id=?1",
            [LEGACY_TASK_EXECUTION_ID],
            |row| row.get(0),
        )
        .unwrap();
    let changed_legacy_execution = original_legacy_execution.replace("b3a1", "b3a2");
    assert_eq!(
        changed_legacy_execution.len(),
        original_legacy_execution.len()
    );
    conn.execute(
        "UPDATE task_attempt_identities SET execution_id=?1 WHERE task_id=?2",
        rusqlite::params![&changed_legacy_execution, LEGACY_TASK_EXECUTION_ID],
    )
    .unwrap();
    assert_ne!(legacy_configured_snapshot(&path), before);
    conn.execute(
        "UPDATE task_attempt_identities SET execution_id=?1 WHERE task_id=?2",
        rusqlite::params![&original_legacy_execution, LEGACY_TASK_EXECUTION_ID],
    )
    .unwrap();
    drop(conn);
    assert_eq!(legacy_configured_snapshot(&path), before);

    arm_configured_migration_failpoint(&path);
    let error = SqliteStore::open_shared_history(&path)
        .err()
        .expect("the configured migration failpoint must abort before commit");
    assert_eq!(error.reason, R::Io);
    assert_eq!(error.sqlite_primary_code, Some(rusqlite::ffi::SQLITE_IOERR));
    assert_eq!(
        error.sqlite_extended_code,
        Some(rusqlite::ffi::SQLITE_IOERR)
    );
    assert_eq!(
            legacy_configured_snapshot(&path),
            before,
            "BEGIN IMMEDIATE must roll back schema, disposition, attachment, charge, retention, and allocation changes"
        );

    let configured = SqliteStore::open_shared_history(&path)
        .expect("the same untagged database must retry after the one-shot failure");
    let state: (i64, i64, i64, i64, i64, i64, i64) = configured
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM workflow_attempt_summaries),
                     (SELECT COUNT(*) FROM workflow_history_attachment),
                     (SELECT COUNT(*) FROM attempt_identities
                      WHERE history_disposition=1),
                     (SELECT COUNT(*) FROM workflow_attempt_summaries
                      WHERE charged_bytes<>16384),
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
                ))
            },
        )
        .unwrap();
    let retained = i64::try_from(rows - 1).unwrap();
    assert_eq!(
        state,
        (
            retained,
            retained,
            i64::try_from(rows).unwrap(),
            0,
            retained * 17_408,
            retained,
            2,
        )
    );
    let persisted_reserves: (Vec<u8>, Vec<u8>) = configured
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT
                     (SELECT reserve FROM workflow_history_rewrite_reserve WHERE singleton=1),
                     (SELECT terminal_reserve FROM workflow_attempt_summaries
                      WHERE attempt_id=?1)",
            [legacy_configured_fixture_identity(4).attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        persisted_reserves,
        (
            LEGACY_REWRITE_RESERVE.to_vec(),
            LEGACY_TERMINAL_RESERVE.to_vec()
        )
    );
    let imported_legacy_authority: (String, i64, Option<String>, String, i64, Option<String>) =
        configured
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT execution_id, ordinal, task_id, owner_surface,
                        history_disposition, history_unavailable_reason
                 FROM attempt_identities WHERE attempt_id=?1",
                [LEGACY_TASK_ATTEMPT_ID],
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
            .unwrap();
    assert_eq!(
        imported_legacy_authority,
        (
            LEGACY_TASK_EXECUTION_ID.to_owned(),
            LEGACY_TASK_ORDINAL,
            Some(LEGACY_TASK_EXECUTION_ID.to_owned()),
            "served_task".to_owned(),
            0,
            None,
        )
    );
    let legacy_table_exists: i64 = configured
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type='table' AND name='task_attempt_identities'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_table_exists, 0);
    assert_legacy_configured_survivors_readable(&configured, true).await;
    drop(configured);

    arm_configured_migration_failpoint(&path);
    drop(
        SqliteStore::open_shared_history(&path)
            .expect("an already-tagged configured open must ignore the migration failpoint"),
    );
    assert!(configured_migration_failpoint_is_armed(&path));
    clear_configured_migration_failpoint();

    let platform_path = directory.path().join("platform-migration-control.sqlite");
    drop(SqliteStore::open(&platform_path).unwrap());
    arm_configured_migration_failpoint(&platform_path);
    drop(
        SqliteStore::open_platform_history(&platform_path)
            .expect("platform migration must ignore the configured-only failpoint"),
    );
    assert!(configured_migration_failpoint_is_armed(&platform_path));
    clear_configured_migration_failpoint();

    arm_configured_migration_failpoint(&platform_path);
    drop(
        SqliteStore::open_platform_history(&platform_path)
            .expect("tagged platform reopen must ignore the configured-only failpoint"),
    );
    assert!(configured_migration_failpoint_is_armed(&platform_path));
    clear_configured_migration_failpoint();
}

#[tokio::test]
async fn r2f0a_b3_protected_over_cap_migration_is_atomic_and_collects_oldest_eligible() {
    use bridge_core::workflow_history::{LedgerUnavailableReason as R, CONFIGURED_SLOT_CHARGE};

    let protected_directory = tempfile::tempdir().unwrap();
    let protected_path = protected_directory.path().join("protected.sqlite");
    let rows = create_legacy_configured_capacity_fixture(&protected_path, false, false);
    let protected_before = legacy_configured_snapshot(&protected_path);
    let error = SqliteStore::open_shared_history(&protected_path)
        .err()
        .expect("an over-cap legacy allocation with no eligible terminal must refuse");
    assert_eq!(error.reason, R::CapacityProtected);
    assert_eq!(error.sqlite_primary_code, None);
    assert_eq!(error.sqlite_extended_code, None);
    assert_eq!(
        legacy_configured_snapshot(&protected_path),
        protected_before,
        "capacity_protected must preserve the complete logical schema and state"
    );

    let eligible_directory = tempfile::tempdir().unwrap();
    let eligible_path = eligible_directory.path().join("eligible.sqlite");
    assert_eq!(
        create_legacy_configured_capacity_fixture(&eligible_path, true, false),
        rows
    );
    let configured = SqliteStore::open_shared_history(&eligible_path).unwrap();
    let first = legacy_configured_fixture_identity(1);
    let second = legacy_configured_fixture_identity(2);
    let third = legacy_configured_fixture_identity(3);
    let survivors: (i64, i64, i64, i64, i64, i64, i64, i64) = {
        let conn = configured.conn.lock().unwrap();
        conn.query_row(
            "SELECT
                     (SELECT COUNT(*) FROM workflow_attempt_summaries
                      WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM workflow_attempt_summaries
                      WHERE attempt_id=?2
                        AND status='terminal' AND pinned=0),
                     (SELECT COUNT(*) FROM workflow_attempt_summaries
                      WHERE attempt_id=?3
                        AND status='terminal' AND pinned=1),
                     (SELECT COUNT(*) FROM workflow_attempt_summaries
                      WHERE status='active'),
                     (SELECT COUNT(*) FROM workflow_history_attachment),
                     charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            rusqlite::params![
                first.attempt_id.as_str(),
                second.attempt_id.as_str(),
                third.attempt_id.as_str()
            ],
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
                ))
            },
        )
        .unwrap()
    };
    let retained = i64::try_from(rows - 1).unwrap();
    assert_eq!(
        survivors,
        (
            0,
            1,
            1,
            i64::try_from(rows - 3).unwrap(),
            retained,
            i64::try_from((rows - 1) * CONFIGURED_SLOT_CHARGE).unwrap(),
            retained,
            2,
        ),
        "only the deterministic oldest eligible row is collected"
    );
    assert_legacy_configured_survivors_readable(&configured, true).await;
}

#[tokio::test]
async fn legacy_pending_cleanup_is_protected_during_over_cap_migration() {
    use bridge_core::workflow_history::WorkflowHistoryStore;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("legacy-cleanup-pending.sqlite");
    create_legacy_configured_capacity_fixture(&path, true, false);
    let first = legacy_configured_fixture_identity(1);
    let second = legacy_configured_fixture_identity(2);
    let mut pending = legacy_configured_fixture_record(1, true).terminal.unwrap();
    pending.cleanup_disposition = "pending".into();
    pending.validate().unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE workflow_attempt_summaries SET terminal_json=?2
                 WHERE attempt_id=?1",
            rusqlite::params![
                first.attempt_id.as_str(),
                serde_json::to_string(&pending).unwrap()
            ],
        )
        .unwrap();

    let configured = SqliteStore::open_shared_history(&path).unwrap();
    assert!(
        configured
            .attempt(&first.attempt_id)
            .await
            .unwrap()
            .is_some(),
        "migration retention must preserve the oldest cleanup-pending row"
    );
    assert!(
        configured
            .attempt(&second.attempt_id)
            .await
            .unwrap()
            .is_none(),
        "migration must instead collect the next oldest eligible row"
    );
    let projection: (i64, i64) = configured
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT pinned, cleanup_pending FROM workflow_attempt_summaries
                 WHERE attempt_id=?1",
            rusqlite::params![first.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(projection, (0, 1));
}

#[tokio::test]
async fn r2f0a_b3_configured_lifecycle_ignores_shared_primary_main_and_pinned_wal() {
    use bridge_core::task_store::TaskStore;
    use bridge_core::workflow_history::{
        LedgerUnavailableReason as R, WorkflowHistoryStore, CONFIGURED_SLOT_CHARGE,
        MAX_CHARGED_BYTES, RETENTION_DAYS,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configured-shared-primary.sqlite");
    let primary = SqliteStore::open(&path).unwrap();
    {
        let conn = primary.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tasks(
                     id, workflow, status, result, created_ms, updated_ms)
                 VALUES('task-b3-large-main', 'unrelated', 'completed',
                        zeroblob(62914560), 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turn_log(turn_id, session_id, attempt, agent, outcome)
                 VALUES('turn-b3-main', 'session-b3-main', 0, 'unrelated', 'completed')",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    assert!(
        std::fs::metadata(&path).unwrap().len()
            > MAX_CHARGED_BYTES - HISTORY_SIDECAR_HEADROOM_BYTES
    );

    let reader = rusqlite::Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    {
        let conn = primary.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tasks(
                     id, workflow, status, result, created_ms, updated_ms)
                 VALUES('task-b3-large-wal', 'unrelated', 'completed',
                        zeroblob(8388608), 2, 2)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turn_log(turn_id, session_id, attempt, agent, outcome)
                 VALUES('turn-b3-wal', 'session-b3-wal', 0, 'unrelated', 'completed')",
            [],
        )
        .unwrap();
    }
    drop(primary);
    let wal_path = std::path::PathBuf::from(format!("{}-wal", path.display()));
    assert!(
        std::fs::metadata(&wal_path)
            .map(|metadata| metadata.len() >= 8 * 1024 * 1024)
            .unwrap_or(false),
        "the live reader must pin a large unrelated primary WAL"
    );

    let configured = SqliteStore::open_shared_history(&path)
        .expect("configured migration must use logical history accounting");
    let primary_task = TaskId::parse("task-b3-normal-primary-operation").unwrap();
    configured
        .create(&primary_task_record(&primary_task, 10))
        .await
        .unwrap();
    assert!(configured.get(&primary_task).await.unwrap().is_some());

    let old = reservation_with_ids(
        "exec-b3111111111111111111111111111111",
        "attempt-b3111111111111111111111111111111",
    );
    configured.reserve(&old).await.unwrap();
    configured
        .mark_prompt_acceptance(&old.identity.attempt_id, "dispatch_uncertain")
        .await
        .unwrap();
    assert!(configured
        .set_pinned(&old.identity.attempt_id, true)
        .await
        .unwrap());
    assert!(configured
        .set_pinned(&old.identity.attempt_id, false)
        .await
        .unwrap());
    configured
        .terminalize(&old.identity.attempt_id, &terminal())
        .await
        .unwrap();

    let boot = reservation_with_ids(
        "exec-b3222222222222222222222222222222",
        "attempt-b3222222222222222222222222222222",
    );
    configured.reserve(&boot).await.unwrap();
    configured
        .mark_prompt_acceptance(&boot.identity.attempt_id, "dispatch_uncertain")
        .await
        .unwrap();
    drop(configured);
    assert!(std::fs::metadata(&wal_path).unwrap().len() >= 8 * 1024 * 1024);
    let configured = SqliteStore::open_shared_history(&path)
        .expect("boot must reopen configured history while the unrelated WAL is pinned");
    assert!(configured.get(&primary_task).await.unwrap().is_some());
    assert_eq!(configured.interrupt_active(4_000).await.unwrap(), 1);
    let recovered = configured
        .attempt(&boot.identity.attempt_id)
        .await
        .unwrap()
        .expect("boot recovery must remain production-readable");
    let mut expected_boot = boot.clone();
    expected_boot.prompt_acceptance = "dispatch_uncertain".into();
    assert_eq!(recovered.reservation, expected_boot);
    assert_eq!(
        recovered.terminal,
        Some(AttemptTerminal {
            completed_ms: 4_000,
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
            prompt_acceptance: "dispatch_uncertain".into(),
            cleanup_disposition: "unknown".into(),
            node_counts: NodeCounts::default(),
            policy_trigger_json: None,
            phase_durations: Vec::new(),
            telemetry_complete: false,
            monotonic_clock: false,
        })
    );

    let mut replacement = reservation_with_ids(
        "exec-b3333333333333333333333333333333",
        "attempt-b3333333333333333333333333333333",
    );
    replacement.started_ms = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    configured.reserve(&replacement).await.unwrap();

    let counters: (i64, i64, i64) = configured
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        counters,
        (i64::try_from(2 * CONFIGURED_SLOT_CHARGE).unwrap(), 2, 1)
    );
    assert!(configured
        .attempt(&old.identity.attempt_id)
        .await
        .unwrap()
        .is_none());

    let stats = SqliteStore::open_configured_history_read_only(&path).unwrap();
    let completed = stats.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(
        completed[0].reservation.identity.attempt_id,
        boot.identity.attempt_id
    );
    let stats_counters: (i64, i64, i64) = stats
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(stats_counters, counters);
    assert!(std::fs::metadata(&wal_path).unwrap().len() >= 8 * 1024 * 1024);
    reader.execute_batch("ROLLBACK").unwrap();

    let platform_path = directory.path().join("platform-physical-control.sqlite");
    let platform_legacy = SqliteStore::open(&platform_path).unwrap();
    platform_legacy
        .conn
        .lock()
        .unwrap()
        .execute(
            "INSERT INTO tasks(
                     id, workflow, status, result, created_ms, updated_ms)
                 VALUES('task-b3-platform-main', 'unrelated', 'completed',
                        zeroblob(62914560), 1, 1)",
            [],
        )
        .unwrap();
    platform_legacy
        .conn
        .lock()
        .unwrap()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(platform_legacy);
    let error = SqliteStore::open_platform_history(&platform_path)
        .err()
        .expect("the same physical-over-cap main state must fail platform admission");
    assert_eq!(error.reason, R::CapacityProtected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2f0a_b3_admin_pin_and_retention_linearize_in_both_commit_orders() {
    use bridge_core::workflow_history::{
        LedgerUnavailableReason as R, WorkflowHistoryStore, CONFIGURED_SLOT_CHARGE, RETENTION_DAYS,
    };

    fn spawn_reserve(
        store: std::sync::Arc<SqliteStore>,
        row: AttemptReservation,
    ) -> std::thread::JoinHandle<Result<(), bridge_core::workflow_history::LedgerError>> {
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(store.reserve(&row))
        })
    }

    fn spawn_pin(
        store: std::sync::Arc<SqliteStore>,
        id: bridge_core::ids::AttemptId,
    ) -> std::thread::JoinHandle<Result<bool, bridge_core::workflow_history::LedgerError>> {
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(store.set_pinned(&id, true))
        })
    }

    let pin_first_directory = tempfile::tempdir().unwrap();
    let pin_first_path = pin_first_directory.path().join("pin-first.sqlite");
    let pin_first_primary =
        std::sync::Arc::new(SqliteStore::open_shared_history(&pin_first_path).unwrap());
    let pin_first_admin =
        std::sync::Arc::new(SqliteStore::open_configured_history_admin(&pin_first_path).unwrap());
    let pin_first_old = reservation_with_ids(
        "exec-b3411111111111111111111111111111",
        "attempt-b3411111111111111111111111111111",
    );
    pin_first_primary.reserve(&pin_first_old).await.unwrap();
    pin_first_primary
        .terminalize(&pin_first_old.identity.attempt_id, &terminal())
        .await
        .unwrap();
    let mut pin_first_replacement = reservation_with_ids(
        "exec-b3422222222222222222222222222222",
        "attempt-b3422222222222222222222222222222",
    );
    pin_first_replacement.started_ms = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;

    let (pin_reached, pin_proceed) =
        arm_history_transaction_pause(&pin_first_path, HistoryTransactionPausePoint::SetPinned);
    let wrong_path =
        canonical_fixture_path(&pin_first_directory.path().join("wrong-pause-path.sqlite"));
    history_transaction_pause(Some(&wrong_path), HistoryTransactionPausePoint::SetPinned);
    assert!(history_transaction_pause_is_armed(
        &pin_first_path,
        HistoryTransactionPausePoint::SetPinned
    ));
    history_transaction_pause(
        Some(&canonical_fixture_path(&pin_first_path)),
        HistoryTransactionPausePoint::Reserve,
    );
    assert!(history_transaction_pause_is_armed(
        &pin_first_path,
        HistoryTransactionPausePoint::SetPinned
    ));
    assert!(matches!(
        pin_reached.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    let pin = spawn_pin(
        pin_first_admin.clone(),
        pin_first_old.identity.attempt_id.clone(),
    );
    pin_reached
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("pin did not acquire the real admission lease");
    let contention = arm_history_admission_contention(&pin_first_path);
    let unrelated = canonical_fixture_path(&pin_first_directory.path().join("unrelated.sqlite"));
    history_admission_contention_observed(Some(&unrelated));
    assert!(history_admission_contention_is_armed(&pin_first_path));
    assert!(!history_admission_contention_is_armed(&unrelated));
    let retention = spawn_reserve(pin_first_primary.clone(), pin_first_replacement);
    contention
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("retention loser did not observe the held admission lease");
    assert!(!history_admission_contention_is_armed(&pin_first_path));
    pin_proceed.send(()).unwrap();
    assert!(pin.join().unwrap().unwrap());
    retention.join().unwrap().unwrap();
    assert!(!history_transaction_pause_is_armed(
        &pin_first_path,
        HistoryTransactionPausePoint::SetPinned
    ));

    let pin_first_record = pin_first_primary
        .attempt(&pin_first_old.identity.attempt_id)
        .await
        .unwrap()
        .expect("retention must observe the committed pin");
    assert!(pin_first_record.reservation.pinned);
    let pin_first_state: (i64, i64, i64, i64, i64) = pin_first_primary
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                     (SELECT history_disposition FROM attempt_identities WHERE attempt_id=?1),
                     charged_bytes, slots_used, terminal_rows
                 FROM workflow_history_allocation WHERE singleton=1",
            rusqlite::params![pin_first_old.identity.attempt_id.as_str()],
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
        .unwrap();
    assert_eq!(
        pin_first_state,
        (
            1,
            1,
            i64::try_from(2 * CONFIGURED_SLOT_CHARGE).unwrap(),
            2,
            1,
        )
    );

    let retention_first_directory = tempfile::tempdir().unwrap();
    let retention_first_path = retention_first_directory
        .path()
        .join("retention-first.sqlite");
    let retention_first_primary =
        std::sync::Arc::new(SqliteStore::open_shared_history(&retention_first_path).unwrap());
    let retention_first_admin = std::sync::Arc::new(
        SqliteStore::open_configured_history_admin(&retention_first_path).unwrap(),
    );
    let retention_first_old = reservation_with_ids(
        "exec-b3511111111111111111111111111111",
        "attempt-b3511111111111111111111111111111",
    );
    retention_first_primary
        .reserve(&retention_first_old)
        .await
        .unwrap();
    retention_first_primary
        .terminalize(&retention_first_old.identity.attempt_id, &terminal())
        .await
        .unwrap();
    let mut retention_first_replacement = reservation_with_ids(
        "exec-b3522222222222222222222222222222",
        "attempt-b3522222222222222222222222222222",
    );
    retention_first_replacement.started_ms = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;

    let (retention_reached, retention_proceed) =
        arm_history_transaction_pause(&retention_first_path, HistoryTransactionPausePoint::Reserve);
    let wrong_path = canonical_fixture_path(
        &retention_first_directory
            .path()
            .join("wrong-pause-path.sqlite"),
    );
    history_transaction_pause(Some(&wrong_path), HistoryTransactionPausePoint::Reserve);
    assert!(history_transaction_pause_is_armed(
        &retention_first_path,
        HistoryTransactionPausePoint::Reserve
    ));
    history_transaction_pause(
        Some(&canonical_fixture_path(&retention_first_path)),
        HistoryTransactionPausePoint::SetPinned,
    );
    assert!(history_transaction_pause_is_armed(
        &retention_first_path,
        HistoryTransactionPausePoint::Reserve
    ));
    assert!(matches!(
        retention_reached.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    let retention = spawn_reserve(retention_first_primary.clone(), retention_first_replacement);
    retention_reached
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("retention did not acquire the real admission lease");
    let contention = arm_history_admission_contention(&retention_first_path);
    let unrelated =
        canonical_fixture_path(&retention_first_directory.path().join("unrelated.sqlite"));
    history_admission_contention_observed(Some(&unrelated));
    assert!(history_admission_contention_is_armed(&retention_first_path));
    assert!(!history_admission_contention_is_armed(&unrelated));
    let pin = spawn_pin(
        retention_first_admin.clone(),
        retention_first_old.identity.attempt_id.clone(),
    );
    contention
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("pin loser did not observe the held admission lease");
    assert!(!history_admission_contention_is_armed(
        &retention_first_path
    ));
    retention_proceed.send(()).unwrap();
    retention.join().unwrap().unwrap();
    assert_eq!(pin.join().unwrap().unwrap_err().reason, R::Schema);
    assert!(!history_transaction_pause_is_armed(
        &retention_first_path,
        HistoryTransactionPausePoint::Reserve
    ));

    assert!(retention_first_primary
        .attempt(&retention_first_old.identity.attempt_id)
        .await
        .unwrap()
        .is_none());
    assert!(retention_first_primary
        .completed_between(0, i64::MAX)
        .await
        .unwrap()
        .is_empty());
    let retention_first_state: (i64, i64, i64, i64, i64, i64) = retention_first_primary
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT
                         (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                         (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                         (SELECT history_disposition FROM attempt_identities WHERE attempt_id=?1),
                         charged_bytes, slots_used, terminal_rows
                     FROM workflow_history_allocation WHERE singleton=1",
            rusqlite::params![retention_first_old.identity.attempt_id.as_str()],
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
        .unwrap();
    assert_eq!(
        retention_first_state,
        (
            0,
            0,
            1,
            i64::try_from(CONFIGURED_SLOT_CHARGE).unwrap(),
            1,
            0,
        )
    );
}

#[tokio::test]
async fn r2f0a_b3_retained_identity_remains_collision_authority_and_parent_lineage() {
    use bridge_core::workflow_history::{
        LedgerUnavailableReason as R, WorkflowHistoryStore, CONFIGURED_SLOT_CHARGE, RETENTION_DAYS,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("retained-authority.sqlite");
    let store = SqliteStore::open_shared_history(&path).unwrap();
    let retained = reservation_with_ids(
        "exec-b3611111111111111111111111111111",
        "attempt-b3611111111111111111111111111111",
    );
    store.reserve(&retained).await.unwrap();
    store
        .terminalize(&retained.identity.attempt_id, &terminal())
        .await
        .unwrap();

    let mut collector = reservation_with_ids(
        "exec-b3622222222222222222222222222222",
        "attempt-b3622222222222222222222222222222",
    );
    collector.started_ms = 2_000 + RETENTION_DAYS * 24 * 60 * 60 * 1_000 + 1;
    store.reserve(&collector).await.unwrap();
    assert!(store
        .attempt(&retained.identity.attempt_id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        store.reserve(&retained).await.unwrap_err().reason,
        R::Collision
    );
    assert_eq!(
        store
            .terminalize(&retained.identity.attempt_id, &terminal())
            .await
            .unwrap_err()
            .reason,
        R::Schema
    );
    assert_eq!(
        store
            .mark_prompt_acceptance(&retained.identity.attempt_id, "dispatch_uncertain",)
            .await
            .unwrap_err()
            .reason,
        R::Schema
    );
    assert_eq!(
        store
            .set_pinned(&retained.identity.attempt_id, true)
            .await
            .unwrap_err()
            .reason,
        R::Schema
    );

    let after_missing_operations: (i64, i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                     (SELECT history_disposition FROM attempt_identities WHERE attempt_id=?1)",
            rusqlite::params![retained.identity.attempt_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(after_missing_operations, (0, 0, 1));

    let child = followup(&retained, "attempt-b3633333333333333333333333333333");
    store.reserve(&child).await.unwrap();
    assert!(store
        .attempt(&child.identity.attempt_id)
        .await
        .unwrap()
        .is_some());
    let final_state: (i64, i64, i64, i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT
                     (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1),
                     (SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1),
                     (SELECT history_disposition FROM attempt_identities WHERE attempt_id=?1),
                     charged_bytes, slots_used
                 FROM workflow_history_allocation WHERE singleton=1",
            rusqlite::params![retained.identity.attempt_id.as_str()],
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
        .unwrap();
    assert_eq!(
        final_state,
        (
            0,
            0,
            1,
            i64::try_from(2 * CONFIGURED_SLOT_CHARGE).unwrap(),
            2,
        )
    );
}

#[test]
fn allocation_and_privacy_bounds_are_closed() {
    assert_eq!(bridge_core::workflow_history::RETENTION_DAYS, 180);
    assert_eq!(bridge_core::workflow_history::MAX_TERMINAL_ROWS, 100_000);
    assert_eq!(
        bridge_core::workflow_history::MAX_CHARGED_BYTES,
        128 * 1024 * 1024
    );
    let mut row = reservation();
    row.workflow = "/private/repository/prompt".into();
    assert!(row.validate().is_err());
    let mut value = terminal();
    value.phase_durations = (0..=bridge_core::workflow_history::MAX_PHASES)
        .map(|n| bridge_core::workflow_history::PhaseDuration {
            phase: format!("p{n}"),
            duration_ms: 1,
        })
        .collect();
    assert!(value.validate().is_err());
}
