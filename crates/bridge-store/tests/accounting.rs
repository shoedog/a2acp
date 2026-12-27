// Before G-A2.2 activation: add checkpoint replay and the complete diagnostic,
// terminal-evidence, and fallible lifecycle forwarding matrix.
use bridge_core::{accounting::*, ids::*, orch::*, task_store::TaskStore};
use bridge_store::sqlite::SqliteStore;
use std::sync::Arc;
/// Reads an INTEGER column as `u64`, rejecting negative values instead of wrapping.
fn u64_col(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(idx)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(idx, value))
}
fn path(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().join("tasks.sqlite")
}
fn usage_path(path: &std::path::Path) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("{}.usage-v1.sqlite", path.display()))
}
fn tokens() -> UsageSnapshot {
    UsageSnapshot {
        terminal: Some(TerminalUsage {
            total_tokens: 15,
            input_tokens: Some(10),
            output_tokens: Some(5),
            thought_tokens: None,
            cached_read_tokens: None,
            cached_write_tokens: None,
        }),
        ..Default::default()
    }
}
fn cost(amount: f64, currency: &str) -> UsageSnapshot {
    UsageSnapshot {
        cost: Some(UsageCost {
            amount,
            currency: currency.into(),
        }),
        ..Default::default()
    }
}
struct Mapping(AtomicUsize);
impl BillingIdentityProviderV1 for Mapping {
    fn identity(&self, _: &str, model: Option<&str>) -> Option<BillingIdentityV1> {
        Some(BillingIdentityV1 {
            billing_mode: model.unwrap_or("api").into(),
            account_group: self.0.load(SeqCst).to_string(),
        })
    }
}
#[tokio::test]
async fn snapshots_reopen_retries_and_frozen_attribution() {
    let dir = tempfile::tempdir().unwrap();
    let path = path(&dir);
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let owner = AttemptIdentity::initial().unwrap();
    let mut service = AccountingV1::new(store.clone());
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(86_399_999));
    let clock_copy = clock.clone();
    service.clock = Arc::new(move || clock_copy.load(SeqCst));
    let mapping = Arc::new(Mapping(AtomicUsize::new(0)));
    service.billing = Some(mapping.clone());
    let query = UsageQueryV1 {
        group_by_utc_day: true,
        ..Default::default()
    };
    let attr = UsageAttributionV1 {
        effective_effort: Some("high".into()),
        ..Default::default()
    };
    for turn in 0..2 {
        let attempt = service
            .start(&owner, AttemptId::mint().unwrap(), attr.clone())
            .await
            .unwrap();
        let id = attempt.id().to_owned();
        clock.store(86_400_001, SeqCst);
        mapping.0.store(1, SeqCst);
        assert!(service
            .start(&owner, AttemptId::parse(&id).unwrap(), Default::default())
            .await
            .is_err());
        let mut usage = tokens();
        usage.terminal.as_mut().unwrap().cached_read_tokens = Some(7);
        let complement = cost(0.0, "USD");
        let backend = AccountingBackendV1::new(script(
            vec![
                Ok(Update::Usage(usage)),
                Ok(Update::Usage(tokens())),
                Ok(Update::Usage(complement)),
                Ok(Update::done("end_turn")),
            ],
            None,
        ));
        let mut stream = dispatch(&backend, attempt).await.unwrap();
        while let Some(item) = next(&mut stream).await {
            item.unwrap();
        }
        store
            .update_usage_attempt_v1(&id, false, Some(tokens()), true)
            .await
            .unwrap();
        let b = &store.usage_summary_v1(&query).await.unwrap().buckets[turn];
        assert_eq!(b.total_tokens.reported_sum, 15);
        assert_eq!(b.cached_read_tokens.reported_sum, 7);
        assert_eq!(b.keys.utc_day, Some(turn as i64));
        assert_eq!(
            b.keys.billing.as_ref().unwrap().account_group,
            turn.to_string()
        );
    }
    let summary = store.usage_summary_v1(&query).await.unwrap();
    assert!(summary.historical_incomplete);
    assert_eq!(summary.buckets.iter().map(|b| b.attempted).sum::<u64>(), 2);
    drop(service);
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    let reopened = store.usage_summary_v1(&query).await.unwrap();
    assert_eq!(
        serde_json::to_value(summary).unwrap(),
        serde_json::to_value(reopened).unwrap()
    );
}
#[tokio::test]
async fn cost_quality_and_occupancy_are_not_charges() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let mut service = AccountingV1::new(store.clone());
    service.billing = Some(Arc::new(Mapping(AtomicUsize::new(0))));
    let owner = AttemptIdentity::initial().unwrap();
    for (amount, currency, mode) in [
        (Some(0.0), "USD", "api"),
        (None, "USD", "api"),
        (Some(-1.0), "USD", "api"),
        (Some(f64::NAN), "USD", "api"),
        (Some(f64::INFINITY), "USD", "api"),
        (Some(2.0), "", "api"),
        (Some(3.0), "USD", "subscription"),
        (Some(4.0), "EUR", "api"),
    ] {
        let attr = UsageAttributionV1 {
            effective_model: Some(mode.into()),
            ..Default::default()
        };
        let a = service
            .start(&owner, AttemptId::mint().unwrap(), attr)
            .await
            .unwrap();
        let mut usage = amount.map(|v| cost(v, currency)).unwrap_or_default();
        usage.used = Some(99999);
        store
            .update_usage_attempt_v1(a.id(), true, Some(usage), false)
            .await
            .unwrap();
        if amount.is_some_and(|v| !v.is_finite() || v < 0.0) || currency.is_empty() {
            store
                .update_usage_attempt_v1(a.id(), false, Some(cost(1.0, "EUR")), false)
                .await
                .unwrap();
        }
        store
            .update_usage_attempt_v1(a.id(), false, None, true)
            .await
            .unwrap();
    }
    let s = store.usage_summary_v1(&Default::default()).await.unwrap();
    assert_eq!(s.buckets.len(), 2);
    let b = &s.buckets[0];
    assert_eq!((b.cost_known, b.cost_missing, b.cost_invalid), (2, 1, 4));
    assert_eq!(b.total_tokens.reported_sum, 0);
    assert_eq!(b.total_tokens.missing_count, 7);
    assert_eq!(b.cost_by_currency.len(), 2);
    assert_eq!(b.cost_by_currency["USD"], 0.0);
    assert_eq!(b.cost_by_currency["EUR"], 4.0);
}
#[cfg(unix)]
#[tokio::test]
async fn aliases_and_retained_identity_refuse_without_sentinel_mutation() {
    use std::os::unix::fs::symlink;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        for hard in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = path(&dir);
            let store = SqliteStore::open_history(&path).unwrap();
            let sentinel = dir.path().join("sentinel.sqlite");
            let db = rusqlite::Connection::open(&sentinel).unwrap();
            db.execute_batch("CREATE TABLE sentinel(x); INSERT INTO sentinel VALUES(7);")
                .unwrap();
            drop(db);
            let before = std::fs::read(&sentinel).unwrap();
            let alias =
                std::path::PathBuf::from(format!("{}{suffix}", usage_path(&path).display()));
            if hard {
                std::fs::hard_link(&sentinel, alias).unwrap();
            } else {
                symlink(&sentinel, alias).unwrap();
            }
            assert!(
                store.usage_summary_v1(&Default::default()).await.is_err(),
                "accepted alias {suffix} hard={hard}"
            );
            let reader = SqliteStore::open_history_read_only(&path).unwrap();
            assert!(reader.usage_summary_v1(&Default::default()).await.is_err());
            assert_eq!(std::fs::read(&sentinel).unwrap(), before);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = path(&dir);
    let store = SqliteStore::open(&path).unwrap();
    store.usage_summary_v1(&Default::default()).await.unwrap();
    let usage = usage_path(&path);
    std::fs::rename(&usage, dir.path().join("retained")).unwrap();
    std::fs::write(&usage, b"replacement").unwrap();
    assert!(store.usage_summary_v1(&Default::default()).await.is_err());
    assert_eq!(std::fs::read(usage).unwrap(), b"replacement");
}

fn write_lock_test_usage(conn: &rusqlite::Connection, id: &str) {
    assert_eq!(
        conn.execute(
            "UPDATE usage_attempts_v1 SET record_json=json_set(record_json,
             '$.usage', json(?2), '$.dispatched', json('true'), '$.finalized', json('true'))
             WHERE id=?1",
            rusqlite::params![id, serde_json::to_string(&tokens()).unwrap()],
        )
        .unwrap(),
        1
    );
}

// Run in a fresh process: SQLite's process-local inode bookkeeping must not
// conceal a lost POSIX lock in the parent.
#[test]
fn accounting_lock_child() {
    let Some(path) = std::env::var_os("A2A_ACCOUNTING_LOCK_TEST_DB") else {
        return;
    };
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let begin = conn.execute_batch("BEGIN IMMEDIATE");
    if let Ok(id) = std::env::var("A2A_ACCOUNTING_LOCK_TEST_UPDATE") {
        begin.unwrap();
        write_lock_test_usage(&conn, &id);
        conn.execute_batch("COMMIT").unwrap();
    } else {
        assert_eq!(
            begin.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy),
            "another process acquired a writer lock while A1 held BEGIN IMMEDIATE"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn accounting_identity_checks_and_teardown_preserve_process_locks() {
    let dir = tempfile::tempdir().unwrap();
    let path = path(&dir);
    let a1 = Arc::new(SqliteStore::open_history(&path).unwrap());
    let service = AccountingV1::new(a1.clone());
    let first = start(&service).await;
    let second = start(&service).await;
    let a2 = SqliteStore::open_history(&path).unwrap();
    a2.usage_summary_v1(&Default::default()).await.unwrap();
    let usage = usage_path(&path);
    let probe = |update: Option<&str>| {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "accounting_lock_child", "--nocapture"])
            .env("A2A_ACCOUNTING_LOCK_TEST_DB", &usage)
            .env_remove("A2A_ACCOUNTING_LOCK_TEST_UPDATE");
        if let Some(id) = update {
            cmd.env("A2A_ACCOUNTING_LOCK_TEST_UPDATE", id);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "child failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };

    // This SQLite connection is A1's paused writer. Do not write until all the
    // probes finish, so a failed regression cannot corrupt the test database.
    let writer = rusqlite::Connection::open(&usage).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    probe(None);
    a2.usage_summary_v1(&Default::default()).await.unwrap();
    probe(None);
    // Admission of a new same-inode reader and teardown of either handle must
    // also leave A1's process locks intact.
    let reader = SqliteStore::open_history_read_only(&path).unwrap();
    reader.usage_summary_v1(&Default::default()).await.unwrap();
    probe(None);
    drop(reader);
    probe(None);
    drop(a2);
    probe(None);

    write_lock_test_usage(&writer, first.id());
    writer.execute_batch("COMMIT").unwrap();
    probe(Some(second.id()));
    drop(writer);
    drop(service);
    drop(a1);
    let reopened = SqliteStore::open_history(&path).unwrap();
    let summary = reopened
        .usage_summary_v1(&Default::default())
        .await
        .unwrap();
    assert_eq!(summary.buckets.len(), 1);
    assert_eq!(summary.buckets[0].attempted, 2);
    assert_eq!(summary.buckets[0].pending, 0);
    assert_eq!(summary.buckets[0].total_tokens.reported_sum, 30);
}

use bridge_core::{
    accounting_backend::AccountingBackendV1, domain::Part, error::BridgeError, ports::*,
};
use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Mutex,
    },
    task::{Context, Poll},
};
struct Script(
    Mutex<VecDeque<Result<Update, BridgeError>>>,
    AtomicUsize,
    Option<BridgeError>,
);
impl Stream for Script {
    type Item = Result<Update, BridgeError>;
    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.lock().unwrap().pop_front())
    }
}
#[async_trait::async_trait]
impl AgentBackend for Script {
    async fn prompt(&self, _: &SessionId, _: Vec<Part>) -> Result<BackendStream, BridgeError> {
        self.1.fetch_add(1, SeqCst);
        if let Some(error) = &self.2 {
            return Err(error.clone());
        }
        Ok(Box::pin(Script(
            Mutex::new(std::mem::take(&mut *self.0.lock().unwrap())),
            AtomicUsize::new(0),
            None,
        )))
    }
    async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
        Err(BridgeError::CancelTimeout)
    }
    fn capabilities(&self) -> AgentSessionCaps {
        AgentSessionCaps {
            resume: true,
            ..Default::default()
        }
    }
    async fn set_host_custody(&self, _: bool) -> Result<(), BridgeError> {
        Err(BridgeError::IdentityUnavailable)
    }
    async fn preserve_checkout_v1(
        &self,
        _: &SessionId,
        _: CheckoutPreservationReasonV1,
    ) -> CheckoutPreservationV1 {
        CheckoutPreservationV1::Preserved
    }
}
async fn next(stream: &mut BackendStream) -> Option<Result<Update, BridgeError>> {
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}
fn script(events: Vec<Result<Update, BridgeError>>, error: Option<BridgeError>) -> Arc<Script> {
    Arc::new(Script(
        Mutex::new(events.into()),
        AtomicUsize::new(0),
        error,
    ))
}
async fn dispatch(
    backend: &dyn AgentBackend,
    attempt: PreparedUsageAttemptV1,
) -> Result<BackendStream, BridgeError> {
    backend
        .prompt_accounted_v1(&SessionId::parse("s").unwrap(), vec![], attempt, None)
        .await
}
async fn start(service: &AccountingV1) -> PreparedUsageAttemptV1 {
    service
        .start(
            &AttemptIdentity::initial().unwrap(),
            AttemptId::mint().unwrap(),
            Default::default(),
        )
        .await
        .unwrap()
}
#[tokio::test]
async fn interrupted_capture_stays_pending_after_reopen() {
    for (error, ending) in [
        (Some(BridgeError::AgentTimedOut), "stream"),
        (Some(BridgeError::CancelTimeout), "stream"),
        (Some(BridgeError::FrameError), "stream"),
        (Some(BridgeError::agent_crashed("closed")), "stream"),
        (Some(BridgeError::AgentTimedOut), "prompt"),
        (None, "eof"),
        (None, "drop"),
        (None, "done"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = path(&dir);
        let store = Arc::new(SqliteStore::open(&path).unwrap());
        let service = AccountingV1::new(store.clone());
        let immediate = ending == "prompt";
        let eof = ending == "eof";
        let dropped = ending == "drop";
        let mut events = vec![Ok(Update::Usage(cost(1.25, "USD")))];
        if let Some(error) = &error {
            events.push(Err(error.clone()));
        } else if !eof {
            events.push(Ok(Update::done("end_turn")));
        }
        let pending = ending != "done";
        let backend =
            AccountingBackendV1::new(script(events, immediate.then(|| error.clone().unwrap())));
        let result = dispatch(&backend, start(&service).await).await;
        if immediate {
            assert_eq!(result.err(), error);
        } else {
            let mut stream = result.unwrap();
            let item = next(&mut stream).await.unwrap().unwrap();
            assert!(matches!(item, Update::Usage(_)));
            if !dropped {
                let item = next(&mut stream).await.unwrap();
                if let Some(error) = error {
                    assert_eq!(item.unwrap_err(), error);
                } else if eof {
                    assert!(item.is_err());
                } else {
                    assert!(matches!(item, Ok(Update::Done { .. })));
                }
            }
        }
        drop(service);
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        let s = store.usage_summary_v1(&Default::default()).await.unwrap();
        let b = &s.buckets[0];
        assert_eq!(b.pending, u64::from(pending));
        assert_eq!(b.cost_partial, pending);
        if !immediate {
            let db = rusqlite::Connection::open(usage_path(&path)).unwrap();
            let json: String = db
                .query_row("SELECT record_json FROM usage_attempts_v1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let row: UsageAttemptV1 = serde_json::from_str(&json).unwrap();
            assert_eq!(row.usage.cost.unwrap().amount, 1.25);
        }
    }
}
#[tokio::test]
async fn capture_persistence_failures_and_context_free_refusals() {
    for phase in ["start", "usage", "completion", "preparation"] {
        let dir = tempfile::tempdir().unwrap();
        let path = path(&dir);
        let store = Arc::new(SqliteStore::open(&path).unwrap());
        store.usage_summary_v1(&Default::default()).await.unwrap();
        let db = rusqlite::Connection::open(usage_path(&path)).unwrap();
        db.execute_batch("PRAGMA journal_mode=PERSIST").unwrap();
        let predicate = if phase == "start" { "INSERT" } else { "UPDATE" };
        let when = match phase {
            "usage" => "WHEN json_extract(NEW.record_json, '$.usage.cost') IS NOT NULL",
            "completion" => "WHEN json_extract(NEW.record_json, '$.finalized')=1",
            _ => "",
        };
        if phase != "preparation" {
            db.execute_batch(&format!("CREATE TRIGGER refuse BEFORE {predicate} ON usage_attempts_v1 {when} BEGIN SELECT RAISE(ABORT, 'test failure'); END;")).unwrap();
        }
        let service = AccountingV1::new(store.clone());
        let inner = script(
            vec![
                Ok(Update::Usage(cost(1.0, "USD"))),
                Ok(Update::done("end_turn")),
            ],
            None,
        );
        let backend = AccountingBackendV1::new(inner.clone());
        let session = SessionId::parse("s").unwrap();
        assert!(backend.prompt(&session, vec![]).await.is_err());
        let observers = BackendObservers::diagnostic_only(Arc::new(
            bridge_core::diagnostics::NoopDiagnosticObserver::default(),
        ));
        assert!(backend
            .prompt_with_observers(&session, vec![], observers.clone())
            .await
            .is_err());
        let attempt = service
            .start(
                &AttemptIdentity::initial().unwrap(),
                AttemptId::mint().unwrap(),
                Default::default(),
            )
            .await;
        if phase == "start" {
            assert!(attempt.is_err());
            assert_eq!(inner.1.load(SeqCst), 0);
            continue;
        }
        if phase == "preparation" {
            attempt.unwrap().preparation_failed().await.unwrap();
        } else {
            let mut stream = backend
                .prompt_accounted_v1(&session, vec![], attempt.unwrap(), Some(observers))
                .await
                .unwrap();
            if phase == "completion" {
                let item = next(&mut stream).await.unwrap().unwrap();
                assert!(matches!(item, Update::Usage(_)));
            }
            assert_eq!(
                next(&mut stream).await.unwrap().unwrap_err(),
                BridgeError::StoreFailure
            );
        }
        assert!(backend.capabilities().resume);
        let cancelled = backend.cancel(&session).await;
        assert_eq!(cancelled, Err(BridgeError::CancelTimeout));
        let custody = backend.set_host_custody(true).await;
        assert_eq!(custody, Err(BridgeError::IdentityUnavailable));
        let reason = CheckoutPreservationReasonV1::NodeFailure;
        let preserved = backend.preserve_checkout_v1(&session, reason).await;
        assert_eq!(preserved, CheckoutPreservationV1::Preserved);
        drop(service);
        drop(store);
        drop(db);
        let store = SqliteStore::open(&path).unwrap();
        let s = store.usage_summary_v1(&Default::default()).await.unwrap();
        assert_eq!(s.buckets[0].pending, u64::from(phase != "preparation"));
    }
}

use bridge_core::{
    governance::*,
    workflow_history::{AttemptReservation, ExecutionSurface, WorkflowHistoryStore},
};
fn policy(
    selectors: Vec<BudgetSelectorV1>,
    turns: Option<u64>,
    cap: Option<u64>,
) -> BudgetPolicyV1 {
    BudgetPolicyV1::new(
        selectors
            .into_iter()
            .enumerate()
            .map(|(i, selector)| BudgetRuleV1 {
                id: format!("rule-{i}"),
                selector,
                limits: BudgetLimitsV1 {
                    turns,
                    terminal_tokens: cap,
                },
            })
            .collect(),
        vec![TurnAllowanceV1 {
            target: candidate(),
            terminal_tokens: 10.try_into().unwrap(),
        }],
    )
    .unwrap()
}
fn candidate() -> BudgetCandidateV1 {
    BudgetCandidateV1 {
        agent: AgentId::parse("a").unwrap(),
        model: None,
    }
}
async fn owner_record(store: &SqliteStore, owner: &AttemptIdentity, started: i64) {
    if store.attempt(&owner.attempt_id).await.unwrap().is_none() {
        store
            .reserve(&AttemptReservation {
                identity: owner.clone(),
                task_id: None,
                workflow: "test".into(),
                task_class: "test".into(),
                surface: ExecutionSurface::Offline,
                policy: "test".into(),
                workload_fingerprint: "test".into(),
                started_ms: started.max(1),
                workload_fingerprint_complete: true,
                prompt_acceptance: "not_dispatched".into(),
                pinned: false,
            })
            .await
            .unwrap();
    }
}
async fn prepared(
    store: &SqliteStore,
    owner: &AttemptIdentity,
    started: i64,
) -> (AttemptId, BudgetContextV1) {
    prepared_for(store, owner, started, &candidate()).await
}
async fn prepared_for(
    store: &SqliteStore,
    owner: &AttemptIdentity,
    started: i64,
    candidate: &BudgetCandidateV1,
) -> (AttemptId, BudgetContextV1) {
    owner_record(store, owner, started).await;
    let id = AttemptId::mint().unwrap();
    store
        .start_usage_attempt_v1(&UsageAttemptV1 {
            id: id.as_str().into(),
            attribution: UsageAttributionV1 {
                execution: Some(owner.execution_id.as_str().into()),
                run_attempt: Some(owner.attempt_id.as_str().into()),
                agent: candidate.agent.as_str().into(),
                effective_model: candidate.model.clone(),
                ..Default::default()
            },
            started_ms: started,
            utc_day: started.div_euclid(86_400_000),
            dispatched: false,
            finalized: false,
            usage: Default::default(),
            cost_invalid: false,
        })
        .await
        .unwrap();
    (
        id,
        BudgetContextV1 {
            request: BudgetRequestIdV1::Execution(owner.execution_id.clone()),
            workflow_run: Some(owner.execution_id.clone()),
        },
    )
}
async fn admission(
    store: &SqliteStore,
    p: Option<&BudgetPolicyV1>,
    a: &(AttemptId, BudgetContextV1),
) -> BudgetAdmissionOutcomeV1 {
    store
        .admit_usage_attempt_v1(p, &a.0, &a.1, &candidate())
        .await
}
fn refused(outcome: BudgetAdmissionOutcomeV1, reason: BudgetRefusalReasonV1) {
    match outcome {
        BudgetAdmissionOutcomeV1::Refused(r) => assert_eq!(r.reason, reason),
        other => panic!("expected {reason:?}, got {other:?}"),
    }
}
fn admitted(outcome: BudgetAdmissionOutcomeV1) -> BudgetReservationV1 {
    match outcome {
        BudgetAdmissionOutcomeV1::Admitted(p) => p.into_reservation(),
        other => panic!("{other:?}"),
    }
}
fn saved(db: &rusqlite::Connection, id: &AttemptId) -> serde_json::Value {
    let s: String = db
        .query_row(
            "SELECT record_json FROM governance_reservations_v1 WHERE id=?1",
            [id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&s).unwrap()
}
#[tokio::test]
async fn governance_atomic_scopes_identity_and_policy() {
    use BudgetRefusalReasonV1 as R;
    for selector in [
        BudgetSelectorV1::EachWorkflowRun,
        BudgetSelectorV1::UtcDayAgent(candidate().agent),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = path(&dir);
        let store = SqliteStore::open(&path).unwrap();
        let owner = AttemptIdentity::initial().unwrap();
        let a = prepared(&store, &owner, i64::MAX / 2).await;
        let db = rusqlite::Connection::open(usage_path(&path)).unwrap();
        db.execute_batch("PRAGMA journal_mode=PERSIST").unwrap();
        db.execute("UPDATE usage_coverage_v1 SET started_ms=0", [])
            .unwrap();
        let p = BudgetPolicyV1::new(
            vec![
                BudgetRuleV1 {
                    id: "a-request".into(),
                    selector: BudgetSelectorV1::EachRequest,
                    limits: BudgetLimitsV1 {
                        turns: Some(5),
                        terminal_tokens: None,
                    },
                },
                BudgetRuleV1 {
                    id: "z-blocking".into(),
                    selector,
                    limits: BudgetLimitsV1 {
                        turns: Some(0),
                        terminal_tokens: None,
                    },
                },
            ],
            vec![],
        )
        .unwrap();
        refused(admission(&store, Some(&p), &a).await, R::LimitExceeded);
        let count: u64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name LIKE 'governance_%'",
                [],
                |r| u64_col(r, 0),
            )
            .unwrap();
        assert_eq!(count, 0);
        let row: String = db
            .query_row("SELECT record_json FROM usage_attempts_v1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            !serde_json::from_str::<UsageAttemptV1>(&row)
                .unwrap()
                .dispatched
        );
    }
    let store = SqliteStore::open_in_memory().unwrap();
    let owner = AttemptIdentity::initial().unwrap();
    let a = prepared(&store, &owner, i64::MAX / 2).await;
    let p = policy(
        vec![
            BudgetSelectorV1::EachRequest,
            BudgetSelectorV1::EachWorkflowRun,
        ],
        Some(4),
        None,
    );
    let mut wrong = candidate();
    wrong.model = Some("other".into());
    refused(
        store
            .admit_usage_attempt_v1(Some(&p), &a.0, &a.1, &wrong)
            .await,
        R::IdentityMismatch,
    );
    let mut other = a.1.clone();
    other.request = BudgetRequestIdV1::Execution(ExecutionId::mint().unwrap());
    refused(
        store
            .admit_usage_attempt_v1(Some(&p), &a.0, &other, &candidate())
            .await,
        R::UnsupportedRoute,
    );
    admitted(admission(&store, Some(&p), &a).await);
    refused(admission(&store, Some(&p), &a).await, R::DuplicateAttempt);
    let b = prepared(&store, &owner, i64::MAX / 2).await;
    refused(admission(&store, None, &b).await, R::PolicyMismatch);
    let mut fake_owner = b.1.clone();
    fake_owner.request = BudgetRequestIdV1::Execution(ExecutionId::mint().unwrap());
    fake_owner.workflow_run = None;
    refused(
        store
            .admit_usage_attempt_v1(None, &b.0, &fake_owner, &candidate())
            .await,
        R::IdentityMismatch,
    );
    let changed = policy(vec![BudgetSelectorV1::EachRequest], Some(5), None);
    refused(
        admission(&store, Some(&changed), &b).await,
        R::PolicyMismatch,
    );
    let renamed = BudgetPolicyV1::new(
        p.rules()
            .iter()
            .cloned()
            .map(|mut r| {
                r.id.push('x');
                r
            })
            .collect(),
        vec![],
    )
    .unwrap();
    refused(
        admission(&store, Some(&renamed), &b).await,
        R::PolicyMismatch,
    );
    let mut no_parent = b.1.clone();
    no_parent.workflow_run = None;
    refused(
        store
            .admit_usage_attempt_v1(Some(&p), &b.0, &no_parent, &candidate())
            .await,
        R::IdentityMismatch,
    );
}
#[tokio::test]
async fn governance_reopen_high_water_finalization_and_rollback() {
    let notices = Arc::new(AtomicUsize::new(0));
    // Avoid tracing's single-dispatcher fast path caching another thread's disabled interest.
    let _fallback = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _subscriber = tracing::subscriber::set_default(Notices(notices.clone()));
    let dir = tempfile::tempdir().unwrap();
    let path = path(&dir);
    let owner = AttemptIdentity::initial().unwrap();
    let p = policy(vec![BudgetSelectorV1::EachRequest], None, Some(u64::MAX));
    let store = SqliteStore::open(&path).unwrap();
    let a = prepared(&store, &owner, i64::MAX / 2).await;
    admitted(admission(&store, Some(&p), &a).await);
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    let db = rusqlite::Connection::open(usage_path(&path)).unwrap();
    db.execute_batch("PRAGMA journal_mode=PERSIST").unwrap();
    assert_eq!(saved(&db, &a.0)["liability"]["Pending"], 10);
    for n in [20, 5] {
        let mut u = tokens();
        u.terminal.as_mut().unwrap().total_tokens = n;
        store
            .update_usage_attempt_v1(a.0.as_str(), true, Some(u), false)
            .await
            .unwrap();
    }
    assert_eq!(saved(&db, &a.0)["liability"]["Pending"], 20);
    db.execute_batch("CREATE TRIGGER fail BEFORE UPDATE ON usage_attempts_v1 BEGIN SELECT RAISE(ABORT, 'failure'); END;").unwrap();
    assert!(store
        .update_usage_attempt_v1(a.0.as_str(), false, Some(tokens()), true)
        .await
        .is_err());
    assert_eq!(saved(&db, &a.0)["liability"]["Pending"], 20);
    db.execute_batch("DROP TRIGGER fail").unwrap();
    for _ in 0..2 {
        store
            .update_usage_attempt_v1(a.0.as_str(), false, Some(tokens()), true)
            .await
            .unwrap();
    }
    assert_eq!(saved(&db, &a.0)["liability"]["Known"], 15);
    assert_eq!(notices.load(SeqCst), 1); // failed settlement and duplicate finalization emit nothing
    let low = prepared(&store, &AttemptIdentity::initial().unwrap(), i64::MAX / 2).await;
    admitted(admission(&store, Some(&p), &low).await);
    let mut u = tokens();
    u.terminal.as_mut().unwrap().total_tokens = 5;
    store
        .update_usage_attempt_v1(low.0.as_str(), false, Some(u), true)
        .await
        .unwrap();
    assert_eq!(saved(&db, &low.0)["liability"]["Known"], 5);
    assert_eq!(notices.load(SeqCst), 1);
    let b = prepared(&store, &owner, i64::MAX / 2).await;
    admitted(admission(&store, Some(&p), &b).await);
    store
        .update_usage_attempt_v1(b.0.as_str(), false, None, true)
        .await
        .unwrap();
    let c = prepared(&store, &owner, i64::MAX / 2).await;
    refused(
        admission(&store, Some(&p), &c).await,
        BudgetRefusalReasonV1::UnknownMeasurement,
    );
    assert_eq!(saved(&db, &b.0)["liability"]["Unknown"]["retained"], 10);
    // Full u64 never narrows.
    let fresh = AttemptIdentity::initial().unwrap();
    let d = prepared(&store, &fresh, i64::MAX / 2).await;
    admitted(admission(&store, Some(&p), &d).await);
    let mut u = tokens();
    u.terminal.as_mut().unwrap().total_tokens = u64::MAX;
    store
        .update_usage_attempt_v1(d.0.as_str(), false, Some(u), true)
        .await
        .unwrap();
    assert_eq!(
        saved(&db, &d.0)["liability"]["Known"].as_u64(),
        Some(u64::MAX)
    );
    let e = prepared(&store, &fresh, i64::MAX / 2).await;
    refused(
        admission(&store, Some(&p), &e).await,
        BudgetRefusalReasonV1::Overflow,
    );
}
#[tokio::test]
async fn governance_coverage_history_day_and_disabled() {
    use BudgetRefusalReasonV1 as R;
    let store = SqliteStore::open_in_memory().unwrap();
    let a = prepared(&store, &AttemptIdentity::initial().unwrap(), 86_399_999).await;
    let p = policy(
        vec![BudgetSelectorV1::UtcDayAgent(candidate().agent)],
        Some(5),
        None,
    );
    refused(admission(&store, Some(&p), &a).await, R::IncompleteCoverage);
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(1));
    let copy = clock.clone();
    let store =
        SqliteStore::open_in_memory_with_clock(Arc::new(move || copy.load(SeqCst))).unwrap();
    store.usage_summary_v1(&Default::default()).await.unwrap();
    let a = prepared(&store, &AttemptIdentity::initial().unwrap(), 86_399_999).await;
    clock.store(86_400_001, SeqCst);
    let r = admitted(admission(&store, Some(&p), &a).await);
    assert_eq!((r.admission_day, r.admitted_ms), (1, 86_400_001));
    clock.store(172_800_001, SeqCst);
    store
        .update_usage_attempt_v1(a.0.as_str(), false, Some(tokens()), true)
        .await
        .unwrap();
    assert_eq!(
        store
            .usage_summary_v1(&Default::default())
            .await
            .unwrap()
            .buckets[0]
            .total_tokens
            .reported_sum,
        15
    );
    // Admission on the next day does not charge preparation's or completion's day.
    let next = prepared(&store, &AttemptIdentity::initial().unwrap(), 172_800_001).await;
    assert_eq!(
        admitted(admission(&store, Some(&p), &next).await).admission_day,
        2
    );
    let dir = tempfile::tempdir().unwrap();
    let path = path(&dir);
    let store = SqliteStore::open(&path).unwrap();
    let owner = AttemptIdentity::initial().unwrap();
    let a = prepared(&store, &owner, i64::MAX / 2).await;
    assert!(matches!(
        admission(&store, None, &a).await,
        BudgetAdmissionOutcomeV1::Ungoverned
    ));
    let db = rusqlite::Connection::open(usage_path(&path)).unwrap();
    db.execute_batch("PRAGMA journal_mode=PERSIST").unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE 'governance_%'",
            [],
            |r| u64_col(r, 0)
        )
        .unwrap(),
        0
    );
    let p = policy(vec![BudgetSelectorV1::EachRequest], Some(1), None);
    store
        .update_usage_attempt_v1(a.0.as_str(), true, Some(tokens()), true)
        .await
        .unwrap();
    let b = prepared(&store, &owner, i64::MAX / 2).await;
    refused(admission(&store, Some(&p), &b).await, R::LimitExceeded);
    let p = policy(vec![BudgetSelectorV1::EachRequest], Some(4), None);
    admitted(admission(&store, Some(&p), &b).await);
    let c = prepared(&store, &owner, i64::MAX / 2).await;
    let d = prepared(&store, &owner, i64::MAX / 2).await;
    store
        .update_usage_attempt_v1(c.0.as_str(), true, None, false)
        .await
        .unwrap();
    refused(admission(&store, Some(&p), &d).await, R::IncompleteCoverage);
    store
        .update_usage_attempt_v1(c.0.as_str(), false, None, true)
        .await
        .unwrap();
    admitted(admission(&store, Some(&p), &d).await); // unknown tokens do not block turns
    db.execute("UPDATE governance_reservations_v1 SET record_json='{}'", [])
        .unwrap();
    refused(
        admission(&store, Some(&p), &d).await,
        R::AccountingUnavailable,
    );
}

#[test]
fn governance_process_child() {
    let Some(path) = std::env::var_os("A2A_GOVERNANCE_TEST_DB") else {
        return;
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let store = SqliteStore::open_history(std::path::Path::new(&path)).unwrap();
        let id = AttemptId::parse(std::env::var("A2A_GOVERNANCE_TEST_ATTEMPT").unwrap()).unwrap();
        let context: BudgetContextV1 =
            serde_json::from_str(&std::env::var("A2A_GOVERNANCE_TEST_CONTEXT").unwrap()).unwrap();
        let p = policy(vec![BudgetSelectorV1::EachRequest], Some(1), Some(10));
        let gate = std::path::PathBuf::from(std::env::var_os("A2A_GOVERNANCE_TEST_GATE").unwrap());
        std::fs::write(gate.with_extension(id.as_str()), b"ready").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !gate.exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        match admission(&store, Some(&p), &(id, context)).await {
            BudgetAdmissionOutcomeV1::Admitted(_) => (),
            BudgetAdmissionOutcomeV1::Refused(r)
                if r.reason == BudgetRefusalReasonV1::LimitExceeded =>
            {
                std::process::exit(23)
            }
            other => panic!("{other:?}"),
        }
    });
}
#[tokio::test]
async fn governance_independent_processes_compete_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = path(&dir);
    let store = SqliteStore::open_history(&path).unwrap();
    let owner = AttemptIdentity::initial().unwrap();
    let a = prepared(&store, &owner, i64::MAX / 2).await;
    let b = prepared(&store, &owner, i64::MAX / 2).await;
    let gate = dir.path().join("gate");
    let mut children: Vec<_> = [&a, &b]
        .into_iter()
        .map(|a| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "governance_process_child"])
                .env("A2A_GOVERNANCE_TEST_DB", &path)
                .env("A2A_GOVERNANCE_TEST_GATE", &gate)
                .env("A2A_GOVERNANCE_TEST_ATTEMPT", a.0.as_str())
                .env(
                    "A2A_GOVERNANCE_TEST_CONTEXT",
                    serde_json::to_string(&a.1).unwrap(),
                )
                .spawn()
                .unwrap()
        })
        .collect();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while [&a, &b]
        .iter()
        .any(|a| !gate.with_extension(a.0.as_str()).exists())
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    std::fs::write(&gate, b"go").unwrap();
    let mut codes: Vec<_> = children
        .iter_mut()
        .map(|c| c.wait().unwrap().code().unwrap())
        .collect();
    codes.sort();
    assert_eq!(codes, [0, 23]);
    drop(store);
    let db = rusqlite::Connection::open(usage_path(&path)).unwrap();
    db.execute_batch("PRAGMA journal_mode=PERSIST").unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM governance_reservations_v1", [], |r| {
            u64_col(r, 0)
        })
        .unwrap(),
        1
    );
    assert_eq!(db.query_row("SELECT count(*) FROM usage_attempts_v1 WHERE json_extract(record_json, '$.dispatched')=1", [], |r| u64_col(r, 0)).unwrap(), 1);
    assert_eq!(db.query_row("SELECT json_extract(record_json, '$.liability.Pending') FROM governance_reservations_v1", [], |r| u64_col(r, 0)).unwrap(), 10);
}

// A thread-local subscriber keeps the completion assertion independent of other tests' logs.
struct Notices(Arc<AtomicUsize>);
impl tracing::field::Visit for Notices {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message"
            && format!("{value:?}") == "governed turn completed above its token allowance"
        {
            self.0.fetch_add(1, SeqCst);
        }
    }
}
impl tracing::Subscriber for Notices {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() == "bridge_store::sqlite" {
            event.record(&mut Notices(self.0.clone()));
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
#[tokio::test]
async fn governance_new_token_scope_requires_pending_coverage() {
    use BudgetRefusalReasonV1 as R;
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 100)).unwrap();
    let owner = AttemptIdentity::initial().unwrap();
    let a = prepared(&store, &owner, 100).await;
    let turns = policy(vec![BudgetSelectorV1::EachRequest], Some(10), None);
    admitted(admission(&store, Some(&turns), &a).await);
    let b = prepared(&store, &owner, 100).await;
    let token = policy(vec![BudgetSelectorV1::EachWorkflowRun], None, Some(10));
    let combined = BudgetPolicyV1::new(
        [turns.rules(), token.rules()]
            .concat()
            .into_iter()
            .enumerate()
            .map(|(i, mut r)| {
                r.id = format!("rule-{i}");
                r
            })
            .collect(),
        token.allowances().to_vec(),
    )
    .unwrap();
    refused(
        admission(&store, Some(&combined), &b).await,
        R::PolicyMismatch,
    );
    let mut u = tokens();
    u.terminal.as_mut().unwrap().total_tokens = 1;
    store
        .update_usage_attempt_v1(a.0.as_str(), false, Some(u), true)
        .await
        .unwrap();
    refused(
        admission(&store, Some(&combined), &b).await,
        R::LimitExceeded,
    ); // finalized actual + new allowance
    let token = policy(vec![BudgetSelectorV1::EachWorkflowRun], None, Some(11));
    let mut rules = turns.rules().to_vec();
    let mut r = token.rules()[0].clone();
    r.id = "rule-1".into();
    rules.push(r);
    let p = BudgetPolicyV1::new(rules, token.allowances().to_vec()).unwrap();
    admitted(admission(&store, Some(&p), &b).await); // failed admissions published no binding
    let c = prepared(&store, &owner, 100).await;
    let changed = BudgetPolicyV1::new(
        p.rules().to_vec(),
        vec![TurnAllowanceV1 {
            target: candidate(),
            terminal_tokens: 11.try_into().unwrap(),
        }],
    )
    .unwrap();
    refused(
        admission(&store, Some(&changed), &c).await,
        R::PolicyMismatch,
    );
    let missing = BudgetPolicyV1::new(p.rules().to_vec(), vec![]).unwrap();
    refused(
        admission(&store, Some(&missing), &c).await,
        R::PolicyMismatch,
    );
}
#[tokio::test]
async fn governance_lazy_bootstrap_and_unproven_owners() {
    use BudgetRefusalReasonV1 as R;
    let store = Arc::new(SqliteStore::open_in_memory_with_clock(Arc::new(|| 101)).unwrap());
    let owner = AttemptIdentity::initial().unwrap();
    owner_record(&store, &owner, 90).await;
    let mut accounting = AccountingV1::new(store.clone());
    accounting.clock = Arc::new(|| 100); // captured before lazy sidecar initialization at 101
    let p = policy(vec![BudgetSelectorV1::EachRequest], Some(2), None);
    for _ in 0..2 {
        let a = accounting
            .start(
                &owner,
                AttemptId::mint().unwrap(),
                UsageAttributionV1 {
                    agent: "a".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let ctx = BudgetContextV1 {
            request: BudgetRequestIdV1::Execution(owner.execution_id.clone()),
            workflow_run: Some(owner.execution_id.clone()),
        };
        admitted(
            store
                .admit_usage_attempt_v1(
                    Some(&p),
                    &AttemptId::parse(a.id()).unwrap(),
                    &ctx,
                    &candidate(),
                )
                .await,
        );
    }
    assert_eq!(
        store
            .usage_summary_v1(&Default::default())
            .await
            .unwrap()
            .coverage_start_ms,
        101
    );
    let legacy = AttemptIdentity::initial().unwrap();
    owner_record(&store, &legacy, 90).await;
    store
        .mark_prompt_acceptance(&legacy.attempt_id, "dispatch_uncertain")
        .await
        .unwrap();
    let a = prepared(&store, &legacy, 100).await;
    refused(admission(&store, Some(&p), &a).await, R::IncompleteCoverage);
    // No ledger birth record is also not affirmative evidence of a fresh owner.
    let unknown = AttemptIdentity::initial().unwrap();
    let a = accounting
        .start(
            &unknown,
            AttemptId::mint().unwrap(),
            UsageAttributionV1 {
                agent: "a".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let ctx = BudgetContextV1 {
        request: BudgetRequestIdV1::Execution(unknown.execution_id),
        workflow_run: None,
    };
    refused(
        store
            .admit_usage_attempt_v1(
                Some(&p),
                &AttemptId::parse(a.id()).unwrap(),
                &ctx,
                &candidate(),
            )
            .await,
        R::IncompleteCoverage,
    );
}
#[tokio::test]
async fn governance_corruption_replacement_and_unrelated_history() {
    use BudgetRefusalReasonV1 as R;
    let dir = tempfile::tempdir().unwrap();
    let path = path(&dir);
    let store = SqliteStore::open(&path).unwrap();
    let p = policy(vec![BudgetSelectorV1::EachRequest], Some(2), None);
    for _ in 0..100 {
        let a = prepared(&store, &AttemptIdentity::initial().unwrap(), i64::MAX / 2).await;
        admitted(admission(&store, Some(&p), &a).await);
        store
            .update_usage_attempt_v1(a.0.as_str(), false, Some(tokens()), true)
            .await
            .unwrap();
    }
    let db = rusqlite::Connection::open(usage_path(&path)).unwrap();
    db.execute_batch("PRAGMA journal_mode=PERSIST; CREATE TRIGGER no_rewrite BEFORE UPDATE ON governance_reservations_v1 BEGIN SELECT RAISE(ABORT, 'unrelated write'); END;").unwrap();
    let a = prepared(&store, &AttemptIdentity::initial().unwrap(), i64::MAX / 2).await;
    admitted(admission(&store, Some(&p), &a).await);
    db.execute_batch("DROP TRIGGER no_rewrite").unwrap();
    let b = prepared(&store, &AttemptIdentity::initial().unwrap(), i64::MAX / 2).await;
    let original = saved(&db, &a.0).to_string();
    for invalid in ["-1", "18446744073709551616", "\"invalid\""] {
        db.execute("UPDATE governance_reservations_v1 SET record_json=json_set(record_json, '$.liability.Pending', json(?1)) WHERE id=?2", rusqlite::params![invalid, a.0.as_str()]).unwrap();
        refused(
            admission(&store, Some(&p), &b).await,
            R::AccountingUnavailable,
        );
    }
    db.execute(
        "UPDATE governance_reservations_v1 SET record_json=?1 WHERE id=?2",
        rusqlite::params![original, a.0.as_str()],
    )
    .unwrap();
    drop(db);
    let usage = usage_path(&path);
    std::fs::rename(&usage, dir.path().join("retained")).unwrap();
    std::fs::write(&usage, b"replacement").unwrap();
    refused(
        admission(&store, Some(&p), &b).await,
        R::AccountingUnavailable,
    );
    assert_eq!(std::fs::read(usage).unwrap(), b"replacement");
}

#[tokio::test]
async fn governance_amendment_omitted_policy_across_executions() {
    let dir = tempfile::tempdir().unwrap();
    let path = path(&dir);
    let store = SqliteStore::open(&path).unwrap();
    let a = prepared(&store, &AttemptIdentity::initial().unwrap(), i64::MAX / 2).await;
    assert!(matches!(
        admission(&store, None, &a).await,
        BudgetAdmissionOutcomeV1::Ungoverned
    ));
    let db = rusqlite::Connection::open(usage_path(&path)).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE 'governance_%'",
            [],
            |r| u64_col(r, 0)
        )
        .unwrap(),
        0
    );
    let p = policy(vec![BudgetSelectorV1::EachRequest], Some(2), None);
    admitted(admission(&store, Some(&p), &a).await);
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    let b = prepared(&store, &AttemptIdentity::initial().unwrap(), i64::MAX / 2).await;
    refused(
        admission(&store, None, &b).await,
        BudgetRefusalReasonV1::PolicyMismatch,
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM governance_reservations_v1 WHERE id=?1",
            [b.0.as_str()],
            |r| u64_col(r, 0)
        )
        .unwrap(),
        0
    );
    assert!(!db
        .query_row(
            "SELECT json_extract(record_json, '$.dispatched') FROM usage_attempts_v1 WHERE id=?1",
            [b.0.as_str()],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    let binding: String = db
        .query_row(
            "SELECT digest_json FROM governance_policy_v1 WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    store
        .update_usage_attempt_v1(a.0.as_str(), false, Some(tokens()), true)
        .await
        .unwrap();
    assert!(matches!(
        admission(&store, None, &b).await,
        BudgetAdmissionOutcomeV1::Ungoverned
    ));
    assert_eq!(
        db.query_row(
            "SELECT digest_json FROM governance_policy_v1 WHERE singleton=1",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        binding
    );
    // Quiescence is global: unreserved dispatch also blocks dropping the policy.
    store
        .update_usage_attempt_v1(b.0.as_str(), true, None, false)
        .await
        .unwrap();
    let c = prepared(&store, &AttemptIdentity::initial().unwrap(), i64::MAX / 2).await;
    refused(
        admission(&store, None, &c).await,
        BudgetRefusalReasonV1::PolicyMismatch,
    );
}

#[tokio::test]
async fn governance_amendment_other_allowance_and_quiescent_rebind() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 100)).unwrap();
    let owner = AttemptIdentity::initial().unwrap();
    let a = prepared(&store, &owner, 100).await;
    let b_candidate = BudgetCandidateV1 {
        agent: AgentId::parse("b").unwrap(),
        model: None,
    };
    let base = policy(vec![BudgetSelectorV1::EachRequest], None, Some(100));
    let make_policy = |b_allowance: u64| {
        BudgetPolicyV1::new(
            base.rules().to_vec(),
            vec![
                base.allowances()[0].clone(),
                TurnAllowanceV1 {
                    target: b_candidate.clone(),
                    terminal_tokens: b_allowance.try_into().unwrap(),
                },
            ],
        )
        .unwrap()
    };
    let original = make_policy(100);
    let changed = make_policy(1);
    admitted(admission(&store, Some(&original), &a).await);
    let b = prepared_for(&store, &owner, 100, &b_candidate).await;
    refused(
        store
            .admit_usage_attempt_v1(Some(&changed), &b.0, &b.1, &b_candidate)
            .await,
        BudgetRefusalReasonV1::PolicyMismatch,
    );
    let mut actual = tokens();
    actual.terminal.as_mut().unwrap().total_tokens = 99;
    store
        .update_usage_attempt_v1(a.0.as_str(), false, Some(actual), true)
        .await
        .unwrap();
    let c = prepared(&store, &owner, 100).await;
    refused(
        admission(&store, Some(&changed), &c).await,
        BudgetRefusalReasonV1::LimitExceeded,
    );
    // Even a renamed rule must count A's finalized actual under the rebound policy.
    let mut rules = changed.rules().to_vec();
    rules[0].id = "renamed".into();
    let renamed = BudgetPolicyV1::new(rules, changed.allowances().to_vec()).unwrap();
    refused(
        admission(&store, Some(&renamed), &c).await,
        BudgetRefusalReasonV1::LimitExceeded,
    );
    let reservation = admitted(
        store
            .admit_usage_attempt_v1(Some(&changed), &b.0, &b.1, &b_candidate)
            .await,
    );
    assert_eq!(reservation.policy_digest, changed.digest());
    // The old digest is now rejected while B is pending.
    refused(
        admission(&store, Some(&original), &c).await,
        BudgetRefusalReasonV1::PolicyMismatch,
    );
}

#[tokio::test]
async fn governance_amendment_prior_day_unreserved_dispatch() {
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(1));
    let copy = clock.clone();
    let store =
        SqliteStore::open_in_memory_with_clock(Arc::new(move || copy.load(SeqCst))).unwrap();
    let a = prepared(&store, &AttemptIdentity::initial().unwrap(), 1).await;
    store
        .update_usage_attempt_v1(a.0.as_str(), true, None, false)
        .await
        .unwrap();
    clock.store(86_400_001, SeqCst);
    let b = prepared(&store, &AttemptIdentity::initial().unwrap(), 86_400_001).await;
    let p = policy(
        vec![BudgetSelectorV1::UtcDayAgent(candidate().agent)],
        Some(1),
        None,
    );
    refused(
        admission(&store, Some(&p), &b).await,
        BudgetRefusalReasonV1::IncompleteCoverage,
    );
    store
        .update_usage_attempt_v1(a.0.as_str(), false, Some(tokens()), true)
        .await
        .unwrap();
    admitted(admission(&store, Some(&p), &b).await);
}

#[tokio::test]
async fn resolved_raw_model_recorded_without_mutating_effective_model_or_billing_key() {
    use bridge_core::accounting_backend::AccountingBackendV1;
    use bridge_core::catalog::AgentCaps;
    use bridge_core::domain::Part;
    use bridge_core::error::BridgeError;
    use bridge_core::ports::{AgentBackend, BackendResourceFlightV1, BackendStream, Update};
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct VecStream(VecDeque<Result<Update, BridgeError>>);
    impl bridge_core::ports::Stream for VecStream {
        type Item = Result<Update, BridgeError>;
        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    struct CatalogStubBackend {
        raw_model: Option<String>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for CatalogStubBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            Ok(Box::pin(VecStream(VecDeque::from(vec![
                Ok(Update::Usage(tokens())),
                Ok(Update::done("end_turn")),
            ]))))
        }
        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            Ok(BackendResourceFlightV1::LegacyV2)
        }
        fn session_catalog(&self, _session: &SessionId) -> Option<AgentCaps> {
            Some(AgentCaps {
                current_model: self.raw_model.clone(),
                ..Default::default()
            })
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct SelectorBilling;
    impl BillingIdentityProviderV1 for SelectorBilling {
        fn identity(&self, agent: &str, model: Option<&str>) -> Option<BillingIdentityV1> {
            (agent == "claude" && model == Some("opus")).then(|| BillingIdentityV1 {
                billing_mode: "subscription".into(),
                account_group: "team-opus".into(),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let db_path = path(&dir);
    let store = Arc::new(SqliteStore::open(&db_path).unwrap());
    let mut service = AccountingV1::new(store.clone());
    service.billing = Some(Arc::new(SelectorBilling));

    let load_row = |id: &str| -> UsageAttemptV1 {
        let conn = rusqlite::Connection::open(usage_path(&db_path)).unwrap();
        let raw: String = conn
            .query_row(
                "SELECT record_json FROM usage_attempts_v1 WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    };

    // 1. Alias selector "opus" stays in effective_model + billing while adapter-confirmed
    //    raw ID "default" is persisted in resolved_raw_model.
    let owner = AttemptIdentity::initial().unwrap();
    let attempt = service
        .start(
            &owner,
            AttemptId::mint().unwrap(),
            UsageAttributionV1 {
                agent: "claude".into(),
                effective_model: Some("opus".into()),
                // Caller-supplied value must be cleared at start; only adapter catalog populates it.
                resolved_raw_model: Some("caller-forged".into()),
                attempt_kind: "direct".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let attempt_id = attempt.id().to_owned();
    let backend = AccountingBackendV1::new(Arc::new(CatalogStubBackend {
        raw_model: Some("default".into()),
    }));
    let session = SessionId::parse("sess-alias-1").unwrap();
    let mut stream = backend
        .prompt_accounted_v1(&session, vec![], attempt, None)
        .await
        .unwrap();
    while let Some(item) = next(&mut stream).await {
        let _ = item.unwrap();
    }

    let row = load_row(&attempt_id);
    assert_eq!(row.id, attempt_id);
    assert_eq!(row.attribution.effective_model.as_deref(), Some("opus"));
    assert_eq!(
        row.attribution.resolved_raw_model.as_deref(),
        Some("default")
    );
    assert_eq!(
        row.attribution.billing,
        Some(BillingIdentityV1 {
            billing_mode: "subscription".into(),
            account_group: "team-opus".into(),
        })
    );
    assert!(row.dispatched && row.finalized);

    // Finalized row ignores any subsequent resolved_raw_model writes.
    store
        .update_usage_attempt_with_resolved_model_v1(&attempt_id, false, None, true, Some("other"))
        .await
        .unwrap();
    let reloaded = load_row(&attempt_id);
    assert_eq!(
        reloaded.attribution.resolved_raw_model.as_deref(),
        Some("default")
    );

    // Summarization continues to group and filter by frozen effective_model ("opus").
    let summary = store
        .usage_summary_v1(&UsageQueryV1 {
            effective_model: Some("opus".into()),
            group_by_agent: true,
            group_by_model: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(summary.buckets.len(), 1);
    assert_eq!(
        summary.buckets[0].keys.effective_model.as_deref(),
        Some("opus")
    );

    // 2. Legacy JSON without `resolved_raw_model` deserializes cleanly as None and omits the key.
    let legacy_json = r#"{"id":"attempt-legacy","attribution":{"execution":null,"run_attempt":null,"node":null,"agent":"claude","effective_model":"opus","effective_effort":null,"effective_mode":null,"turn":null,"workflow":null,"attempt_kind":"direct","billing":null},"started_ms":1,"utc_day":0,"dispatched":true,"finalized":true,"usage":{"used":null,"size":null,"cost":null,"at_ms":1},"cost_invalid":false}"#;
    let parsed: UsageAttemptV1 = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(parsed.attribution.resolved_raw_model, None);
    let reencoded = serde_json::to_string(&parsed).unwrap();
    assert!(!reencoded.contains("resolved_raw_model"));

    // 3. `prompt_polled` path also records sanitized `resolved_raw_model`, while unsafe/secret/
    //    path/oversized catalog values are rejected and never written to raw SQLite JSON.
    let oversized = "m".repeat(300);
    for unsafe_value in [
        "sk-live-secret1234567890",
        "Bearer my-secret-token",
        "/Users/alice/private/model",
        "bad\nmodel",
        " model-with-space",
        oversized.as_str(),
    ] {
        let attempt = service
            .start(
                &owner,
                AttemptId::mint().unwrap(),
                UsageAttributionV1 {
                    agent: "claude".into(),
                    effective_model: Some("opus".into()),
                    attempt_kind: "direct".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let bad_id = attempt.id().to_owned();
        let bad_backend = AccountingBackendV1::new(Arc::new(CatalogStubBackend {
            raw_model: Some(unsafe_value.to_owned()),
        }));
        let mut stream = bad_backend
            .prompt_accounted_v1(&session, vec![], attempt, None)
            .await
            .unwrap();
        while let Some(item) = next(&mut stream).await {
            let _ = item.unwrap();
        }
        // Direct store update must also reject unsafe values for defense in depth.
        store
            .update_usage_attempt_with_resolved_model_v1(
                &bad_id,
                false,
                None,
                true,
                Some(unsafe_value),
            )
            .await
            .unwrap();
        let conn = rusqlite::Connection::open(usage_path(&db_path)).unwrap();
        let raw_json: String = conn
            .query_row(
                "SELECT record_json FROM usage_attempts_v1 WHERE id=?1",
                [&bad_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !raw_json.contains("resolved_raw_model") && !raw_json.contains(unsafe_value),
            "unsafe catalog value {unsafe_value:?} leaked into SQLite JSON: {raw_json}"
        );
    }

    // 4. `prompt_prepared_v1` with `with_provider_poll` (the `prompt_polled` path used by
    //    workflows and served fallback) records adapter-confirmed raw model IDs.
    let polled_observed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let polled_turn = bridge_core::translator::AccountingSelectionV1::new(
        owner.clone(),
        UsageAttributionV1 {
            agent: "claude".into(),
            effective_model: Some("opus".into()),
            attempt_kind: "node".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .start(&service)
    .await
    .unwrap()
    .with_provider_poll(polled_observed);
    let polled_id = polled_turn.attribution().turn.clone().unwrap();
    let polled_backend = AccountingBackendV1::new(Arc::new(CatalogStubBackend {
        raw_model: Some("claude-opus-5-6".into()),
    }));
    let mut stream = polled_backend
        .prompt_prepared_v1(&session, vec![], polled_turn.into_attempt(), None)
        .await
        .unwrap();
    while let Some(item) = next(&mut stream).await {
        let _ = item.unwrap();
    }
    let polled_row = load_row(&polled_id);
    assert_eq!(
        polled_row.attribution.effective_model.as_deref(),
        Some("opus")
    );
    assert_eq!(
        polled_row.attribution.resolved_raw_model.as_deref(),
        Some("claude-opus-5-6")
    );

    // 5. Confirmed `resolved_raw_model` is persisted immediately on prompt open so a stream
    //    error or premature EOF before Usage/Done still preserves attribution (without finalizing).
    struct FailingStreamBackend {
        raw_model: String,
        emit_error: bool,
    }
    #[async_trait::async_trait]
    impl AgentBackend for FailingStreamBackend {
        async fn prompt(&self, _: &SessionId, _: Vec<Part>) -> Result<BackendStream, BridgeError> {
            let items: Vec<Result<Update, BridgeError>> = if self.emit_error {
                vec![
                    Ok(Update::Text("partial".into())),
                    Err(BridgeError::AgentTimedOut),
                ]
            } else {
                vec![Ok(Update::Text("partial-eof".into()))]
            };
            Ok(Box::pin(VecStream(VecDeque::from(items))))
        }
        async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        fn session_catalog(&self, _: &SessionId) -> Option<AgentCaps> {
            Some(AgentCaps {
                models: vec![self.raw_model.clone()],
                current_model: Some(self.raw_model.clone()),
                ..Default::default()
            })
        }
        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            Ok(BackendResourceFlightV1::LegacyV2)
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    for (emit_error, use_polled) in [(true, false), (false, false), (true, true), (false, true)] {
        let backend = AccountingBackendV1::new(Arc::new(FailingStreamBackend {
            raw_model: "claude-opus-5-6".into(),
            emit_error,
        }));
        let (attempt_id, mut stream) = if use_polled {
            let observed = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let turn = bridge_core::translator::AccountingSelectionV1::new(
                owner.clone(),
                UsageAttributionV1 {
                    agent: "claude".into(),
                    effective_model: Some("opus".into()),
                    attempt_kind: "node".into(),
                    ..Default::default()
                },
            )
            .unwrap()
            .start(&service)
            .await
            .unwrap()
            .with_provider_poll(observed);
            let id = turn.attribution().turn.clone().unwrap();
            let s = backend
                .prompt_prepared_v1(&session, vec![], turn.into_attempt(), None)
                .await
                .unwrap();
            (id, s)
        } else {
            let attempt = service
                .start(
                    &owner,
                    AttemptId::mint().unwrap(),
                    UsageAttributionV1 {
                        agent: "claude".into(),
                        effective_model: Some("opus".into()),
                        attempt_kind: "direct".into(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let id = attempt.id().to_owned();
            let s = backend
                .prompt_accounted_v1(&session, vec![], attempt, None)
                .await
                .unwrap();
            (id, s)
        };
        let mut saw_err = false;
        while let Some(item) = next(&mut stream).await {
            if item.is_err() {
                saw_err = true;
            }
        }
        assert!(
            saw_err,
            "stream must fail (emit_error={emit_error}, use_polled={use_polled})"
        );
        let row = load_row(&attempt_id);
        assert!(row.dispatched, "prompt was dispatched");
        assert!(!row.finalized, "stream failed before Done so not finalized");
        assert_eq!(
            row.attribution.resolved_raw_model.as_deref(),
            Some("claude-opus-5-6"),
            "resolved_raw_model must persist before stream error/EOF (emit_error={emit_error}, use_polled={use_polled})"
        );
    }
}

#[tokio::test]
async fn omitted_terminal_token_split_tracks_missing_count_distinct_from_explicit_zero() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("accounting.sqlite");
    let query = UsageQueryV1 {
        group_by_agent: true,
        ..Default::default()
    };

    {
        let store = Arc::new(SqliteStore::open(&store_path).unwrap());
        let service = AccountingV1::new(store.clone());
        let owner = AttemptIdentity::initial().unwrap();
        let attr = UsageAttributionV1 {
            agent: "codex".into(),
            effective_model: Some("gpt-6.2-sol".into()),
            attempt_kind: "direct".into(),
            ..Default::default()
        };

        // Attempt 1: total + output reported, input omitted (None).
        let a1 = service
            .start(&owner, AttemptId::mint().unwrap(), attr.clone())
            .await
            .unwrap();
        store
            .update_usage_attempt_v1(
                a1.id(),
                true,
                Some(UsageSnapshot {
                    terminal: Some(TerminalUsage {
                        total_tokens: 321,
                        input_tokens: None,
                        output_tokens: Some(21),
                        thought_tokens: None,
                        cached_read_tokens: None,
                        cached_write_tokens: None,
                    }),
                    ..Default::default()
                }),
                true,
            )
            .await
            .unwrap();

        // Attempt 2: explicit input=0, output=21.
        let a2 = service
            .start(&owner, AttemptId::mint().unwrap(), attr)
            .await
            .unwrap();
        store
            .update_usage_attempt_v1(
                a2.id(),
                true,
                Some(UsageSnapshot {
                    terminal: Some(TerminalUsage {
                        total_tokens: 21,
                        input_tokens: Some(0),
                        output_tokens: Some(21),
                        thought_tokens: None,
                        cached_read_tokens: None,
                        cached_write_tokens: None,
                    }),
                    ..Default::default()
                }),
                true,
            )
            .await
            .unwrap();
    }

    // Reopen SQLite to verify persisted durability and summary projection.
    let reopened = SqliteStore::open(&store_path).unwrap();
    let summary = reopened.usage_summary_v1(&query).await.unwrap();
    assert_eq!(summary.buckets.len(), 1);
    let bucket = &summary.buckets[0];
    assert_eq!(bucket.total_tokens.reported_sum, 342);
    assert_eq!(bucket.total_tokens.missing_count, 0);
    assert!(!bucket.total_tokens.partial);

    // Input had 1 omitted (None) and 1 explicit Some(0).
    assert_eq!(bucket.input_tokens.reported_sum, 0);
    assert_eq!(bucket.input_tokens.missing_count, 1);
    assert!(bucket.input_tokens.partial);

    // Output was reported on both attempts.
    assert_eq!(bucket.output_tokens.reported_sum, 42);
    assert_eq!(bucket.output_tokens.missing_count, 0);
    assert!(!bucket.output_tokens.partial);

    // Rollback compatibility: a v0.5.3 reader (which requires non-optional
    // `input_tokens: u64` and `output_tokens: u64` on `terminal`) must decode
    // every persisted `record_json` row without error.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct V053TerminalUsage {
        #[allow(dead_code)]
        total_tokens: u64,
        #[allow(dead_code)]
        input_tokens: u64,
        #[allow(dead_code)]
        output_tokens: u64,
    }
    #[derive(serde::Deserialize)]
    struct V053UsageSnapshot {
        #[serde(default)]
        terminal: Option<V053TerminalUsage>,
    }
    #[derive(serde::Deserialize)]
    struct V053AttemptRecord {
        usage: V053UsageSnapshot,
    }
    let conn =
        rusqlite::Connection::open(format!("{}.usage-v1.sqlite", store_path.display())).unwrap();
    let mut stmt = conn
        .prepare("SELECT record_json FROM usage_attempts_v1")
        .unwrap();
    let rows: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 2);
    let mut complete_seen = 0;
    let mut partial_skipped_by_v053 = 0;
    for raw in &rows {
        let parsed: V053AttemptRecord = serde_json::from_str(raw)
            .expect("v0.5.3 rollback reader must decode every persisted usage row");
        if parsed.usage.terminal.is_some() {
            complete_seen += 1;
        } else {
            partial_skipped_by_v053 += 1;
        }
    }
    assert_eq!(complete_seen, 1);
    assert_eq!(partial_skipped_by_v053, 1);
}
