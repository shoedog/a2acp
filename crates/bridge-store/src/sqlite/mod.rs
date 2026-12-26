use bridge_core::accounting::{summarize_v1, UsageAttemptV1, UsageQueryV1, UsageSummaryV1};
// sqlite/mod.rs — SQLite-backed SessionStore, TaskStore, and WorkflowHistoryStore.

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

mod harvest_audit;
mod history_fs;
mod history_validation;
mod session_store;
mod task_store;
mod test_hooks;
mod workflow_history;

use history_fs::*;
use history_validation::*;
use task_store::*;
use test_hooks::*;
use workflow_history::*;
pub use workflow_history::{platform_history_path, select_platform_history};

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

#[cfg(test)]
#[path = "../sqlite_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../sqlite_r2f0a_history_tests.rs"]
mod r2f0a_history_tests;
