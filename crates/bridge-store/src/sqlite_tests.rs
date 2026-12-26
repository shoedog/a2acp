use super::*;
use async_trait::async_trait;
use bridge_core::domain::{
    AgentEntry, AgentKind, Effort, PeerTaskId, PendingKind, PendingRequest, RegistrySnapshot,
};
use bridge_core::execution_policy::{
    ControlEventIdV1, ExecutionPolicyInvocationV1, FanOutPolicyNameV1, HistoryAllocationKindV1,
    LedgerAdmissionV1, NodeCleanupDispositionV1, NodeCleanupV1, NodePrimaryDispositionV1,
    NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
};
use bridge_core::ids::{
    AgentId, AttemptId, BatchId, ContextId, ExecutionId, NodeId, SessionId, TaskId, TurnId,
    WorkflowId,
};
use bridge_core::orch::{TerminalUsage, UsageCost, UsageSnapshot};
use bridge_core::ports::{
    AgentRegistry, FailureClass, Resolved, SessionStore, TraceParent, TurnContext, TurnOutcome,
};
use bridge_core::task_store::{
    BatchRecord, BatchStatus, ChildClaim, MemoryTaskStore, TaskRecord, TaskRecordStatus, TaskStore,
    TurnLogFinalized, TurnLogFinished, TurnUsageFinalization, RETENTION_NEVER_ELIGIBLE_MS,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

type LegacyTurnColumns = (
    Option<i64>,
    String,
    Option<i64>,
    Option<i64>,
    Option<f64>,
    Option<String>,
    Option<String>,
);

fn trec(id: &str, ms: i64) -> TaskRecord {
    TaskRecord {
        id: TaskId::parse(id).unwrap(),
        workflow: "code-review".into(),
        status: TaskRecordStatus::Working,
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

struct SnapshotRegistry {
    entry: Arc<AgentEntry>,
}

#[async_trait]
impl AgentRegistry for SnapshotRegistry {
    async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
        panic!("fresh V3 admission must not resolve a backend")
    }

    fn default_id(&self) -> AgentId {
        self.entry.id.clone()
    }

    async fn apply(&self, _snapshot: RegistrySnapshot) -> Result<(), BridgeError> {
        panic!("fresh V3 admission must not mutate the registry")
    }

    fn entry_snapshot(&self, id: &AgentId) -> Option<Arc<AgentEntry>> {
        (id == &self.entry.id).then(|| self.entry.clone())
    }

    fn list(&self) -> Vec<AgentId> {
        vec![self.entry.id.clone()]
    }
}

fn admission_entry() -> AgentEntry {
    AgentEntry {
        id: AgentId::parse("reader").unwrap(),
        cmd: Some("reader".into()),
        base_url: None,
        api_key_env: None,
        args: vec![],
        kind: AgentKind::Acp,
        model_provider: None,
        model: Some("primary".into()),
        effort: Some(Effort::High),
        mode: Some("read-only".into()),
        preflight: false,
        fallback_models: vec![],
        cwd: None,
        session_cwd: None,
        sandbox: None,
        watchdog: None,
        liveness: None,
        auth_method: None,
        pre_authenticated: false,
        host_fallback_eligible: false,
        rename_new_sessions: false,
        name: None,
        description: None,
        tags: vec![],
        version: None,
        mcp: vec![],
        mcp_delivery: Default::default(),
        extensions: BTreeMap::new(),
    }
}

fn v3_builder_graph_with_prompt(
    prompt_template: &str,
) -> Arc<bridge_workflow::graph::WorkflowGraph> {
    Arc::new(bridge_workflow::graph::WorkflowGraph {
        id: WorkflowId::parse("review").unwrap(),
        nodes: vec![bridge_workflow::graph::WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: NodeId::parse("root").unwrap(),
            agent: AgentId::parse("reader").unwrap(),
            prompt_template: prompt_template.into(),
            inputs: vec![],
            retry: None,
            harvest_sanitization: None,
        }],
        panel: None,
        controls: None,
    })
}

fn v3_builder_graph() -> Arc<bridge_workflow::graph::WorkflowGraph> {
    v3_builder_graph_with_prompt("{{input}}")
}

fn attempt_identity(task: &TaskId, attempt: &AttemptId) -> bridge_core::ids::AttemptIdentity {
    bridge_core::ids::AttemptIdentity {
        execution_id: ExecutionId::parse(task.as_str()).unwrap(),
        attempt_id: attempt.clone(),
        ordinal: 0,
        parent_attempt_id: None,
    }
}

async fn fresh_v3_task_fixture(
    task: &TaskId,
    attempt: &AttemptId,
    ms: i64,
    flight: char,
) -> (
    bridge_core::task_store::TaskAttemptLocator,
    bridge_core::workflow_history::AttemptReservationV3,
    TaskRecord,
) {
    let (locator, reservation, record, _, _) =
        fresh_v3_task_fixture_with_prompt(task, attempt, ms, flight, "{{input}}").await;
    (locator, reservation, record)
}

async fn fresh_v3_task_fixture_with_prompt(
    task: &TaskId,
    attempt: &AttemptId,
    ms: i64,
    flight: char,
    prompt_template: &str,
) -> (
    bridge_core::task_store::TaskAttemptLocator,
    bridge_core::workflow_history::AttemptReservationV3,
    TaskRecord,
    bridge_workflow::admission::AdmittedWorkflowRunV1,
    bridge_workflow::run_spec::WorkflowSnapshotV3,
) {
    use bridge_core::workflow_history::{
        AttemptReservation, AttemptReservationV3, ExecutionSurface, HistoryNodeReservationV3,
        WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
    };

    let identity = attempt_identity(task, attempt);
    let admission = bridge_workflow::admission::WorkflowAdmissionV1::new(
        Arc::new(SnapshotRegistry {
            entry: Arc::new(admission_entry()),
        }),
        Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
        bridge_core::SessionCwd::parse("/repo").unwrap(),
        None,
    );
    let fresh = admission
        .freeze_fresh_v3(
            identity.clone(),
            bridge_workflow::admission::WorkflowAdmissionRequestV1 {
                attempt_id: attempt.clone(),
                graph: v3_builder_graph_with_prompt(prompt_template),
                requested_session_cwd: None,
                policy_invocation: ExecutionPolicyInvocationV1::default(),
                ledger_admission: LedgerAdmissionV1::HistoryLedgerAdmitted {
                    kind: HistoryAllocationKindV1::Configured,
                },
                r2f1b: None,
            },
        )
        .await
        .unwrap();
    bridge_workflow::admission::verify_fresh_r2f1b_admission_v1(&fresh.admitted).unwrap();
    fresh.snapshot.validate().unwrap();
    let snapshot = fresh.snapshot.clone();
    let snapshot_json = String::from_utf8(snapshot.encode().unwrap()).unwrap();
    let controls_json =
        String::from_utf8(snapshot.delivery_spec.controls.encode_canonical().unwrap()).unwrap();
    let nodes = snapshot
        .delivery_spec
        .graph
        .nodes
        .iter()
        .map(|node| node.id.clone())
        .collect::<Vec<_>>();
    let expected_node_count = u32::try_from(nodes.len()).unwrap();
    let reservation_nodes = nodes
        .into_iter()
        .enumerate()
        .map(|(ordinal, node)| HistoryNodeReservationV3 {
            node,
            sorted_ordinal: u32::try_from(ordinal).unwrap(),
            resource_flight_id: bridge_core::resource_flight::ResourceFlightIdV1::parse(format!(
                "resource-flight-{}",
                flight.to_string().repeat(64)
            ))
            .unwrap(),
        })
        .collect::<Vec<_>>();
    let reservation = AttemptReservationV3 {
        schema_version: WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
        reservation: AttemptReservation {
            identity: identity.clone(),
            task_id: Some(task.clone()),
            workflow: snapshot.delivery_spec.graph.id.as_str().to_owned(),
            task_class: "workflow".into(),
            surface: ExecutionSurface::ServedTask,
            policy: "r2f1b".into(),
            workload_fingerprint: snapshot.workload_identity().unwrap(),
            started_ms: ms,
            workload_fingerprint_complete: true,
            prompt_acceptance: "not_dispatched".into(),
            pinned: false,
        },
        controls_fingerprint: snapshot.delivery_spec.controls_fingerprint.clone(),
        workflow_snapshot_digest: snapshot.digest().unwrap(),
        expected_node_count,
        nodes: reservation_nodes,
        controls_json,
    };
    reservation.validate().unwrap();
    let locator = bridge_core::task_store::TaskAttemptLocator {
        identity,
        telemetry_unavailable: None,
    };
    let mut record = trec(task.as_str(), ms);
    record.workflow = snapshot.delivery_spec.graph.id.as_str().to_owned();
    record.workflow_spec_json = Some(snapshot_json);
    (locator, reservation, record, fresh.admitted, snapshot)
}

async fn legacy_v2_spec_json(attempt: &AttemptId) -> String {
    let admission = bridge_workflow::admission::WorkflowAdmissionV1::new(
        Arc::new(SnapshotRegistry {
            entry: Arc::new(admission_entry()),
        }),
        Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
        bridge_core::SessionCwd::parse("/repo").unwrap(),
        None,
    );
    let admitted = admission
        .freeze(bridge_workflow::admission::WorkflowAdmissionRequestV1 {
            attempt_id: attempt.clone(),
            graph: v3_builder_graph(),
            requested_session_cwd: None,
            policy_invocation: ExecutionPolicyInvocationV1::default(),
            ledger_admission: LedgerAdmissionV1::HistoryLedgerAdmitted {
                kind: HistoryAllocationKindV1::Configured,
            },
            r2f1b: None,
        })
        .await
        .unwrap();
    String::from_utf8(admitted.run_spec.encode_snapshot_v2().unwrap()).unwrap()
}

fn legacy_v1_spec_json() -> String {
    serde_json::to_string(v3_builder_graph().as_ref()).unwrap()
}
fn task_v3_reservation(
    task: &TaskId,
    attempt: &bridge_core::ids::AttemptId,
    flight: char,
) -> bridge_core::workflow_history::AttemptReservationV3 {
    use bridge_core::execution_policy::{
        resolve_execution_policy_v1, ExecutionPolicyInvocationV1, Sha256HexV1,
        WorkflowControlDefaultsV1,
    };
    use bridge_core::workflow_history::{
        AttemptReservation, AttemptReservationV3, ExecutionSurface, HistoryNodeReservationV3,
        WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
    };
    let controls = resolve_execution_policy_v1(
        &WorkflowControlDefaultsV1::default(),
        &ExecutionPolicyInvocationV1::default(),
        false,
        bridge_core::execution_policy::PolicyActivationV1::Production,
    )
    .unwrap();
    let controls_json = String::from_utf8(controls.encode_canonical().unwrap()).unwrap();
    let contract = v3_r2f1b_contract();
    let workload_fingerprint = v3_bound_workload_fingerprint(
        v3_delivery_workload_fingerprint(),
        contract.activation,
        &contract.contract_fingerprint,
    );
    AttemptReservationV3 {
        schema_version: WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
        reservation: AttemptReservation {
            identity: bridge_core::ids::AttemptIdentity {
                execution_id: bridge_core::ids::ExecutionId::parse(
                    "exec-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                )
                .unwrap(),
                attempt_id: attempt.clone(),
                ordinal: 0,
                parent_attempt_id: None,
            },
            task_id: Some(task.clone()),
            workflow: "review".into(),
            task_class: "workflow".into(),
            surface: ExecutionSurface::Offline,
            policy: "r2f1b".into(),
            workload_fingerprint,
            started_ms: 1,
            workload_fingerprint_complete: true,
            prompt_acceptance: "not_dispatched".into(),
            pinned: false,
        },
        controls_fingerprint: format!(
            "controls-{}",
            Sha256HexV1::digest(controls_json.as_bytes()).as_str()
        ),
        workflow_snapshot_digest: Sha256HexV1::digest(b"sqlite-task-v3-snapshot"),
        expected_node_count: 1,
        nodes: vec![HistoryNodeReservationV3 {
            node: NodeId::parse("root").unwrap(),
            sorted_ordinal: 0,
            resource_flight_id: bridge_core::resource_flight::ResourceFlightIdV1::parse(format!(
                "resource-flight-{}",
                flight.to_string().repeat(64)
            ))
            .unwrap(),
        }],
        controls_json,
    }
}

fn v3_delivery_workload_fingerprint() -> &'static str {
    "shape"
}

fn v3_r2f1b_contract() -> bridge_core::execution_policy::FrozenR2f1bContractV1 {
    bridge_core::execution_policy::FrozenR2f1bContractV1::with_computed_fingerprint(
        bridge_core::execution_policy::DeadlineActivationV2::AutomaticR2f1b,
        vec![],
    )
    .unwrap()
}

fn v3_bound_workload_fingerprint(
    workload_fingerprint: &str,
    activation: bridge_core::execution_policy::DeadlineActivationV2,
    contract_fingerprint: &bridge_core::execution_policy::Sha256HexV1,
) -> String {
    let mut canonical = Vec::new();
    for value in [
        b"a2a-bridge/workflow-run-spec/bound-workload/v2".as_slice(),
        workload_fingerprint.as_bytes(),
        match activation {
            bridge_core::execution_policy::DeadlineActivationV2::ManualOnlyR2f1a => {
                b"manual_only_r2f1a".as_slice()
            }
            bridge_core::execution_policy::DeadlineActivationV2::AutomaticR2f1b => {
                b"automatic_r2f1b".as_slice()
            }
        },
        contract_fingerprint.as_str().as_bytes(),
    ] {
        canonical.extend_from_slice(&(value.len() as u64).to_be_bytes());
        canonical.extend_from_slice(value);
    }
    format!(
        "bound-{}",
        bridge_core::execution_policy::Sha256HexV1::digest(&canonical).as_str()
    )
}

async fn exercise_v3_task_store<S: TaskStore + ?Sized>(store: &S) {
    use bridge_core::execution_policy::{
        NodeCleanupRecordV2, NodeCleanupV2, NodePrimaryDispositionV1, NodePrimaryRecordV3,
        WorktreePreservationDispositionV1, WorktreePreservationResultV1,
    };
    let task = TaskId::parse("task-v3-seq").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();
    let attempt1 =
        bridge_core::ids::AttemptId::parse("attempt-11111111111111111111111111111111").unwrap();
    let attempt2 =
        bridge_core::ids::AttemptId::parse("attempt-22222222222222222222222222222222").unwrap();
    let row1 = task_v3_reservation(&task, &attempt1, 'a');
    let row2 = task_v3_reservation(&task, &attempt2, 'b');
    let node = NodeId::parse("root").unwrap();
    let op = bridge_core::ids::OperationId::parse("op-v3-seq").unwrap();
    store
        .reserve_node_terminal_rows_v3(&task, &attempt1, &row1)
        .await
        .unwrap();
    assert!(store
        .node_terminal_evidence_v3(&task, &attempt1)
        .await
        .unwrap()
        .is_empty());
    let primary = NodePrimaryRecordV3 {
        schema_version: bridge_core::execution_policy::NODE_PRIMARY_RECORD_SCHEMA_V3,
        primary: NodePrimaryDispositionV1::Completed,
        cause: None,
        prompt_may_have_been_accepted: false,
        degraded_ancestry: false,
        policy_trigger_id: None,
    };
    let primary_json = String::from_utf8(primary.encode_canonical().unwrap()).unwrap();
    let seq1 = store
        .put_node_primary_sequenced_v3(&task, &attempt1, &node, &op, 1, &primary_json)
        .await
        .unwrap();
    store
        .reserve_node_terminal_rows_v3(&task, &attempt2, &row2)
        .await
        .unwrap();
    let seq2 = store
        .put_node_primary_sequenced_v3(&task, &attempt2, &node, &op, 2, &primary_json)
        .await
        .unwrap();
    assert!(seq2 > seq1);
    assert_eq!(
        store
            .put_node_primary_sequenced_v3(&task, &attempt1, &node, &op, 3, &primary_json)
            .await
            .unwrap(),
        seq1
    );
    let mut changed_primary = primary.clone();
    changed_primary.primary = NodePrimaryDispositionV1::Failed;
    let changed_primary_json =
        String::from_utf8(changed_primary.encode_canonical().unwrap()).unwrap();
    assert!(store
        .put_node_primary_sequenced_v3(&task, &attempt1, &node, &op, 4, &changed_primary_json,)
        .await
        .is_err());
    let evidence1 = store
        .node_terminal_evidence_v3(&task, &attempt1)
        .await
        .unwrap();
    let evidence2 = store
        .node_terminal_evidence_v3(&task, &attempt2)
        .await
        .unwrap();
    assert_eq!(evidence1.len(), 1);
    assert_eq!(evidence2.len(), 1);
    assert_eq!(evidence1[0].primary_json, primary_json);
    assert_eq!(evidence2[0].primary_json, primary_json);
    assert!(store
        .node_terminal_evidence_v3(
            &task,
            &bridge_core::ids::AttemptId::parse("attempt-33333333333333333333333333333333")
                .unwrap(),
        )
        .await
        .is_err());
    assert!(store
        .put_node_primary_sequenced_v3(
            &task,
            &bridge_core::ids::AttemptId::parse("attempt-33333333333333333333333333333333")
                .unwrap(),
            &node,
            &op,
            4,
            &primary_json,
        )
        .await
        .is_err());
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
    let cleanup_seq = store
        .settle_node_cleanup_sequenced_v3(&task, &attempt1, &node, &op, 5, &cleanup_json)
        .await
        .unwrap();
    assert!(cleanup_seq > seq2);
    assert_eq!(
        store
            .settle_node_cleanup_sequenced_v3(&task, &attempt1, &node, &op, 6, &cleanup_json,)
            .await
            .unwrap(),
        cleanup_seq
    );
    let mut changed = cleanup;
    changed.cleanup = NodeCleanupV2::Complete { duration_ms: 2 };
    let changed_json = String::from_utf8(changed.encode_canonical().unwrap()).unwrap();
    assert!(store
        .settle_node_cleanup_sequenced_v3(&task, &attempt1, &node, &op, 7, &changed_json,)
        .await
        .is_err());
}

#[tokio::test]
async fn memory_and_sqlite_v3_task_rows_are_attempt_scoped_and_sequence_replay_safe() {
    exercise_v3_task_store(&MemoryTaskStore::new()).await;
    exercise_v3_task_store(&SqliteStore::open_in_memory().unwrap()).await;
}

fn v3_locator(
    task: &TaskId,
    attempt: &AttemptId,
    ordinal: u32,
    parent_attempt_id: Option<AttemptId>,
) -> bridge_core::task_store::TaskAttemptLocator {
    bridge_core::task_store::TaskAttemptLocator {
        identity: bridge_core::ids::AttemptIdentity {
            execution_id: bridge_core::ids::ExecutionId::parse(task.as_str()).unwrap(),
            attempt_id: attempt.clone(),
            ordinal,
            parent_attempt_id,
        },
        telemetry_unavailable: None,
    }
}

fn v3_terminal() -> bridge_core::workflow_history::AttemptTerminal {
    bridge_core::workflow_history::AttemptTerminal {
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
        node_counts: bridge_core::workflow_history::NodeCounts {
            completed: 1,
            ..bridge_core::workflow_history::NodeCounts::default()
        },
        policy_trigger_json: None,
        phase_durations: vec![],
        telemetry_complete: true,
        monotonic_clock: true,
    }
}

async fn exercise_v3_atomic_admission_and_terminal_cas<S: TaskStore + ?Sized>(store: &S) {
    use bridge_core::task_store::DetachedTerminalCas;
    let attempt = AttemptId::parse("attempt-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
    let task = TaskId::parse("exec-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
    let (locator, reservation, record) = fresh_v3_task_fixture(&task, &attempt, 10, 'a').await;
    store
        .create_with_attempt_locator_and_v3_reservation(&record, &locator, &reservation)
        .await
        .unwrap();
    assert_eq!(store.get(&task).await.unwrap().unwrap(), record);
    assert_eq!(
        store.get_attempt_locator(&task).await.unwrap(),
        Some(locator.clone())
    );
    assert!(store
        .node_terminal_evidence_v3(&task, &attempt)
        .await
        .unwrap()
        .is_empty());

    let op = bridge_core::ids::OperationId::parse("op-v3-terminal-cas").unwrap();
    let terminal = v3_terminal();
    let first = store
        .compare_set_detached_terminal_v3(
            &task,
            &attempt,
            &op,
            TaskRecordStatus::Completed,
            Some("done"),
            None,
            terminal.completed_ms,
            &terminal,
        )
        .await
        .unwrap();
    let seq = match first {
        DetachedTerminalCas::Applied { seq } => seq,
        other => panic!("first terminal CAS must apply: {other:?}"),
    };
    assert_eq!(
        store.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Working,
        "pending terminal projection remains private until evidence publication"
    );
    assert_eq!(
        store
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .unwrap()
            .terminal_seq,
        seq
    );
    assert_eq!(
        store
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("done"),
                None,
                terminal.completed_ms,
                &terminal,
            )
            .await
            .unwrap(),
        DetachedTerminalCas::Replayed { seq }
    );
    assert_eq!(
        store
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .unwrap()
            .terminal_seq,
        seq
    );
    assert_eq!(
        store
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("different"),
                None,
                terminal.completed_ms,
                &terminal,
            )
            .await
            .unwrap(),
        DetachedTerminalCas::Conflict
    );
    store
        .mark_terminal_projection_ready(&task, &attempt)
        .await
        .unwrap();
    assert_eq!(store.journal_from(&task, -1).await.unwrap().len(), 1);
    assert_eq!(
        store
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("done"),
                None,
                terminal.completed_ms,
                &terminal,
            )
            .await
            .unwrap(),
        DetachedTerminalCas::Replayed { seq }
    );
    assert_eq!(store.journal_from(&task, -1).await.unwrap().len(), 1);
}

async fn exercise_v3_stale_terminal_writer_is_conflict<S: TaskStore + ?Sized>(store: &S) {
    use bridge_core::task_store::{DetachedTerminalCas, ResumeClaim};
    let attempt = AttemptId::parse("attempt-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
    let task = TaskId::parse("exec-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
    let (locator, reservation, record) = fresh_v3_task_fixture(&task, &attempt, 20, 'b').await;
    store
        .create_with_attempt_locator_and_v3_reservation(&record, &locator, &reservation)
        .await
        .unwrap();
    let next_attempt = AttemptId::parse("attempt-cccccccccccccccccccccccccccccccc").unwrap();
    let next = v3_locator(&task, &next_attempt, 1, Some(attempt.clone()));
    assert_eq!(
        store
            .claim_resume_attempt_with_locator(&task, 3, 21, &locator, &next)
            .await
            .unwrap(),
        ResumeClaim::Resumable { attempt: 1 }
    );
    let op = bridge_core::ids::OperationId::parse("op-v3-stale-cas").unwrap();
    assert_eq!(
        store
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("stale"),
                None,
                v3_terminal().completed_ms,
                &v3_terminal(),
            )
            .await
            .unwrap(),
        DetachedTerminalCas::Conflict
    );
    let row = store.get(&task).await.unwrap().unwrap();
    assert_eq!(row.status, TaskRecordStatus::Working);
    assert_eq!(store.get_attempt_locator(&task).await.unwrap(), Some(next));
    assert!(store
        .pending_terminal_projection(&task)
        .await
        .unwrap()
        .is_none());
    assert!(store.journal_from(&task, -1).await.unwrap().is_empty());
    assert!(store
        .node_terminal_evidence_v3(&task, &attempt)
        .await
        .unwrap()
        .is_empty());
}

async fn exercise_v3_admission_refusals_are_atomic<S: TaskStore + ?Sized>(store: &S) {
    let attempt = AttemptId::parse("attempt-dddddddddddddddddddddddddddddddd").unwrap();
    let task = TaskId::parse("exec-dddddddddddddddddddddddddddddddd").unwrap();
    let (locator, reservation, record) = fresh_v3_task_fixture(&task, &attempt, 30, 'd').await;
    let mut bad_record = record.clone();
    bad_record.workflow_spec_json = None;
    assert!(store
        .create_with_attempt_locator_and_v3_reservation(&bad_record, &locator, &reservation)
        .await
        .is_err());
    assert!(store.get(&task).await.unwrap().is_none());
    assert!(store.get_attempt_locator(&task).await.unwrap().is_none());
    assert!(store
        .node_terminal_evidence_v3(&task, &attempt)
        .await
        .is_err());

    let mut wrong = reservation.clone();
    wrong.reservation.workflow = "other".into();
    assert!(store
        .create_with_attempt_locator_and_v3_reservation(&record, &locator, &wrong)
        .await
        .is_err());
    assert!(store.get(&task).await.unwrap().is_none());

    store
        .create_with_attempt_locator_and_v3_reservation(&record, &locator, &reservation)
        .await
        .unwrap();
    let collision = TaskId::parse("exec-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee").unwrap();
    let (collision_locator, collision_reservation, collision_record) =
        fresh_v3_task_fixture(&collision, &attempt, 31, 'e').await;
    assert!(store
        .create_with_attempt_locator_and_v3_reservation(
            &collision_record,
            &collision_locator,
            &collision_reservation,
        )
        .await
        .is_err());
    assert!(store.get(&collision).await.unwrap().is_none());
}

async fn assert_v3_admission_public_absent<S: TaskStore + ?Sized>(
    store: &S,
    task: &TaskId,
    attempt: &AttemptId,
) {
    assert!(store.get(task).await.unwrap().is_none());
    assert!(store.get_attempt_locator(task).await.unwrap().is_none());
    assert!(store
        .pending_terminal_projection(task)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .node_terminal_evidence_v3(task, attempt)
        .await
        .is_err());
}

fn assert_sqlite_v3_admission_private_absent(
    store: &SqliteStore,
    task: &TaskId,
    attempt: &AttemptId,
) {
    let conn = store.conn.lock().unwrap();
    for sql in [
        "SELECT COUNT(*) FROM tasks WHERE id=?1",
        "SELECT COUNT(*) FROM task_attempt_locators WHERE task_id=?1",
        "SELECT COUNT(*) FROM task_v3_atomic_admissions WHERE task_id=?1",
        "SELECT COUNT(*) FROM task_node_terminals_v3 WHERE task_id=?1",
        "SELECT COUNT(*) FROM task_journal WHERE task_id=?1",
    ] {
        let count: i64 = conn
            .query_row(sql, rusqlite::params![task.as_str()], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "{sql}");
    }
    for sql in [
        "SELECT COUNT(*) FROM attempt_identities WHERE attempt_id=?1",
        "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE attempt_id=?1",
        "SELECT COUNT(*) FROM workflow_history_attachment WHERE attempt_id=?1",
    ] {
        let count: i64 = conn
            .query_row(sql, rusqlite::params![attempt.as_str()], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "{sql}");
    }
}

async fn exercise_v3_reservation_snapshot_digest_binds_exact_snapshot() {
    let attempt = AttemptId::parse("attempt-90909090909090909090909090909090").unwrap();
    let task = TaskId::parse("exec-90909090909090909090909090909090").unwrap();
    let (locator_a, reservation_a, record_a, admitted_a, snapshot_a) =
        fresh_v3_task_fixture_with_prompt(&task, &attempt, 36, '9', "{{input}}").await;
    let (locator_b, reservation_b, record_b, admitted_b, snapshot_b) =
        fresh_v3_task_fixture_with_prompt(&task, &attempt, 36, '9', "altered {{input}}").await;

    bridge_workflow::admission::verify_fresh_r2f1b_admission_v1(&admitted_a).unwrap();
    bridge_workflow::admission::verify_fresh_r2f1b_admission_v1(&admitted_b).unwrap();
    snapshot_a.validate().unwrap();
    snapshot_b.validate().unwrap();
    let encoded_a = snapshot_a.encode().unwrap();
    let encoded_b = snapshot_b.encode().unwrap();
    assert_ne!(encoded_a, encoded_b);
    assert_ne!(snapshot_a.digest().unwrap(), snapshot_b.digest().unwrap());
    assert_eq!(
        record_a.workflow_spec_json.as_deref().unwrap().as_bytes(),
        encoded_a.as_slice()
    );
    assert_eq!(
        record_b.workflow_spec_json.as_deref().unwrap().as_bytes(),
        encoded_b.as_slice()
    );
    assert_eq!(locator_a, locator_b);
    assert_eq!(reservation_a.reservation, reservation_b.reservation);
    assert_eq!(reservation_a.controls_json, reservation_b.controls_json);
    assert_eq!(
        reservation_a.controls_fingerprint,
        reservation_b.controls_fingerprint
    );
    assert_eq!(
        reservation_a.expected_node_count,
        reservation_b.expected_node_count
    );
    assert_eq!(reservation_a.nodes, reservation_b.nodes);

    let memory_accept = MemoryTaskStore::new();
    memory_accept
        .create_with_attempt_locator_and_v3_reservation(&record_a, &locator_a, &reservation_a)
        .await
        .unwrap();
    let memory_reject = MemoryTaskStore::new();
    assert!(memory_reject
        .create_with_attempt_locator_and_v3_reservation(&record_b, &locator_b, &reservation_a)
        .await
        .is_err());
    assert_v3_admission_public_absent(&memory_reject, &task, &attempt).await;
    assert!(memory_reject
        .journal_from(&task, -1)
        .await
        .is_ok_and(|events| events.is_empty()));

    let sqlite_accept = SqliteStore::open_in_memory().unwrap();
    sqlite_accept
        .create_with_attempt_locator_and_v3_reservation(&record_a, &locator_a, &reservation_a)
        .await
        .unwrap();
    let sqlite_reject = SqliteStore::open_in_memory().unwrap();
    assert!(sqlite_reject
        .create_with_attempt_locator_and_v3_reservation(&record_b, &locator_b, &reservation_a)
        .await
        .is_err());
    assert_v3_admission_public_absent(&sqlite_reject, &task, &attempt).await;
    assert_sqlite_v3_admission_private_absent(&sqlite_reject, &task, &attempt);
}

async fn exercise_v3_atomic_admission_rejects_bad_snapshot_bytes<S: TaskStore + ?Sized>(store: &S) {
    let attempt = AttemptId::parse("attempt-12121212121212121212121212121212").unwrap();
    let task = TaskId::parse("exec-12121212121212121212121212121212").unwrap();
    let (locator, reservation, record) = fresh_v3_task_fixture(&task, &attempt, 32, '1').await;
    let canonical = record.workflow_spec_json.clone().unwrap();
    let canonical_value: serde_json::Value = serde_json::from_str(&canonical).unwrap();
    let valid_v2 = serde_json::to_string(&serde_json::json!({
        "run_spec": canonical_value.get("delivery_spec").unwrap().clone(),
        "v": 2,
    }))
    .unwrap();
    let noncanonical_v3 = serde_json::to_string_pretty(&canonical_value).unwrap();
    let mut missing_required = canonical_value.clone();
    missing_required.as_object_mut().unwrap().remove("r2f1b");
    let missing_required = serde_json::to_string(&missing_required).unwrap();
    let mut unknown_field = canonical_value.clone();
    unknown_field
        .as_object_mut()
        .unwrap()
        .insert("unexpected".into(), serde_json::json!(true));
    let unknown_field = serde_json::to_string(&unknown_field).unwrap();
    let mut invalid_roster = canonical_value.clone();
    invalid_roster["delivery_spec"]["node_execution_identities"] = serde_json::json!([]);
    let invalid_roster = serde_json::to_string(&invalid_roster).unwrap();
    let mut bad_fingerprint = canonical_value.clone();
    bad_fingerprint["delivery_spec"]["controls_fingerprint"] = serde_json::json!(
        "controls-0000000000000000000000000000000000000000000000000000000000000000"
    );
    let bad_fingerprint = serde_json::to_string(&bad_fingerprint).unwrap();
    let other_task = TaskId::parse("exec-34343434343434343434343434343434").unwrap();
    let other_attempt = AttemptId::parse("attempt-34343434343434343434343434343434").unwrap();
    let (_, _, other_record) = fresh_v3_task_fixture(&other_task, &other_attempt, 32, '3').await;
    let different_valid_v3 = other_record.workflow_spec_json.unwrap();
    for (case, workflow_spec_json) in [
        ("malformed-json", "{not-json".to_owned()),
        ("legacy-v2", valid_v2),
        ("noncanonical-v3", noncanonical_v3),
        ("missing-required-field", missing_required),
        ("unknown-field", unknown_field),
        ("invalid-node-identity-roster", invalid_roster),
        ("bad-fingerprint", bad_fingerprint),
        ("different-valid-v3", different_valid_v3),
    ] {
        let mut candidate = record.clone();
        candidate.workflow_spec_json = Some(workflow_spec_json);
        assert!(
            store
                .create_with_attempt_locator_and_v3_reservation(&candidate, &locator, &reservation,)
                .await
                .is_err(),
            "{case}: invalid or unbound workflow snapshot bytes must refuse atomically"
        );
        assert!(
            store.get(&task).await.unwrap().is_none(),
            "{case}: task row leaked"
        );
        assert!(
            store.get_attempt_locator(&task).await.unwrap().is_none(),
            "{case}: locator row leaked"
        );
        assert!(
            store
                .node_terminal_evidence_v3(&task, &attempt)
                .await
                .is_err(),
            "{case}: node rows leaked"
        );
    }
}

async fn exercise_v3_terminal_cas_requires_complete_admission_marker<S: TaskStore + ?Sized>(
    store: &S,
) {
    use bridge_core::task_store::DetachedTerminalCas;

    let attempt = AttemptId::parse("attempt-56565656565656565656565656565656").unwrap();
    let task = TaskId::parse("exec-56565656565656565656565656565656").unwrap();
    let (locator, reservation, record) = fresh_v3_task_fixture(&task, &attempt, 33, '5').await;
    store
        .create_with_attempt_locator(&record, &locator)
        .await
        .unwrap();
    store
        .reserve_node_terminal_rows_v3(&task, &attempt, &reservation)
        .await
        .unwrap();
    let op = bridge_core::ids::OperationId::parse("op-v3-incomplete-marker").unwrap();
    let terminal = v3_terminal();
    assert_eq!(
        store
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("done"),
                None,
                terminal.completed_ms,
                &terminal,
            )
            .await
            .unwrap(),
        DetachedTerminalCas::Conflict
    );
    assert_eq!(
        store.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Working
    );
    assert!(store.journal_from(&task, -1).await.unwrap().is_empty());
}

async fn exercise_legacy_or_staged_terminal_replay_requires_v3_admission<S: TaskStore + ?Sized>(
    store: &S,
    case: &str,
    workflow_spec_json: String,
    staged_rows: bool,
    mark_ready: bool,
    task_seed: &str,
    attempt_seed: &str,
) {
    use bridge_core::task_store::DetachedTerminalCas;

    let task = TaskId::parse(task_seed).unwrap();
    let attempt = AttemptId::parse(attempt_seed).unwrap();
    let (locator, reservation, mut record) = fresh_v3_task_fixture(&task, &attempt, 45, '6').await;
    record.workflow_spec_json = Some(workflow_spec_json);
    store
        .create_with_attempt_locator(&record, &locator)
        .await
        .unwrap();
    if staged_rows {
        store
            .reserve_node_terminal_rows_v3(&task, &attempt, &reservation)
            .await
            .unwrap();
    }
    let op = bridge_core::ids::OperationId::parse(format!("op-{case}")).unwrap();
    let terminal = v3_terminal();
    store
        .set_terminal_sequenced_pending(
            &task,
            &op,
            TaskRecordStatus::Completed,
            Some("legacy-done"),
            None,
            terminal.completed_ms,
            &attempt,
            &terminal,
        )
        .await
        .unwrap();
    if mark_ready {
        store
            .mark_terminal_projection_ready(&task, &attempt)
            .await
            .unwrap();
    }
    let before_record = store.get(&task).await.unwrap();
    let before_pending = store.pending_terminal_projection(&task).await.unwrap();
    let before_journal_len = store.journal_from(&task, -1).await.unwrap().len();
    let result = store
        .compare_set_detached_terminal_v3(
            &task,
            &attempt,
            &op,
            TaskRecordStatus::Completed,
            Some("legacy-done"),
            None,
            terminal.completed_ms,
            &terminal,
        )
        .await
        .unwrap();
    assert_eq!(
        result,
        DetachedTerminalCas::Conflict,
        "{case}: terminal replay without a complete atomic V3 marker must conflict"
    );
    assert_eq!(store.get(&task).await.unwrap(), before_record);
    assert_eq!(
        store.pending_terminal_projection(&task).await.unwrap(),
        before_pending
    );
    assert_eq!(
        store.journal_from(&task, -1).await.unwrap().len(),
        before_journal_len
    );
}

async fn exercise_v3_resource_flights_are_globally_unique<S: TaskStore + ?Sized>(store: &S) {
    let first_attempt = AttemptId::parse("attempt-78787878787878787878787878787878").unwrap();
    let first_task = TaskId::parse("exec-78787878787878787878787878787878").unwrap();
    let (first_locator, first_reservation, first_record) =
        fresh_v3_task_fixture(&first_task, &first_attempt, 34, '7').await;
    store
        .create_with_attempt_locator_and_v3_reservation(
            &first_record,
            &first_locator,
            &first_reservation,
        )
        .await
        .unwrap();

    let second_attempt = AttemptId::parse("attempt-89898989898989898989898989898989").unwrap();
    let second_task = TaskId::parse("exec-89898989898989898989898989898989").unwrap();
    let (second_locator, second_reservation, second_record) =
        fresh_v3_task_fixture(&second_task, &second_attempt, 35, '7').await;
    assert!(store
        .create_with_attempt_locator_and_v3_reservation(
            &second_record,
            &second_locator,
            &second_reservation,
        )
        .await
        .is_err());
    assert!(store.get(&second_task).await.unwrap().is_none());
    assert!(store
        .node_terminal_evidence_v3(&second_task, &second_attempt)
        .await
        .is_err());
}

#[tokio::test]
async fn memory_and_sqlite_v3_atomic_admission_and_terminal_cas_match() {
    exercise_v3_atomic_admission_and_terminal_cas(&MemoryTaskStore::new()).await;
    exercise_v3_atomic_admission_and_terminal_cas(&SqliteStore::open_in_memory().unwrap()).await;
}

#[tokio::test]
async fn memory_and_sqlite_v3_stale_terminal_writer_is_rejected_without_mutation() {
    exercise_v3_stale_terminal_writer_is_conflict(&MemoryTaskStore::new()).await;
    exercise_v3_stale_terminal_writer_is_conflict(&SqliteStore::open_in_memory().unwrap()).await;
}

#[tokio::test]
async fn memory_and_sqlite_v3_atomic_admission_refuses_mismatch_without_partial_rows() {
    exercise_v3_admission_refusals_are_atomic(&MemoryTaskStore::new()).await;
    exercise_v3_admission_refusals_are_atomic(&SqliteStore::open_in_memory().unwrap()).await;
}

#[tokio::test]
async fn memory_and_sqlite_v3_reservation_snapshot_digest_binds_exact_snapshot() {
    exercise_v3_reservation_snapshot_digest_binds_exact_snapshot().await;
}

#[tokio::test]
async fn memory_and_sqlite_v3_atomic_admission_refuses_bad_snapshot_bytes_without_partial_rows() {
    exercise_v3_atomic_admission_rejects_bad_snapshot_bytes(&MemoryTaskStore::new()).await;
    exercise_v3_atomic_admission_rejects_bad_snapshot_bytes(
        &SqliteStore::open_in_memory().unwrap(),
    )
    .await;
}

#[tokio::test]
async fn memory_and_sqlite_v3_terminal_cas_requires_complete_admission_marker() {
    exercise_v3_terminal_cas_requires_complete_admission_marker(&MemoryTaskStore::new()).await;
    exercise_v3_terminal_cas_requires_complete_admission_marker(
        &SqliteStore::open_in_memory().unwrap(),
    )
    .await;
}

#[tokio::test]
async fn memory_and_sqlite_legacy_terminal_replay_requires_complete_v3_marker() {
    let v1 = legacy_v1_spec_json();
    let attempt_v2 = AttemptId::parse("attempt-11115656565656565656565656565656").unwrap();
    let v2 = legacy_v2_spec_json(&attempt_v2).await;
    for (case, spec, staged_rows, task, attempt) in [
        (
            "legacy-v1-pending",
            v1.clone(),
            false,
            "exec-11115656565656565656565656565656",
            "attempt-21115656565656565656565656565656",
        ),
        (
            "legacy-v1-ready",
            v1.clone(),
            false,
            "exec-11115656565656565656565656565657",
            "attempt-21115656565656565656565656565657",
        ),
        (
            "legacy-v2-pending",
            v2.clone(),
            false,
            "exec-11115656565656565656565656565658",
            "attempt-11115656565656565656565656565656",
        ),
        (
            "legacy-v2-ready",
            v2.clone(),
            false,
            "exec-11115656565656565656565656565659",
            "attempt-11115656565656565656565656565656",
        ),
        (
            "v3-staged-only-pending",
            String::new(),
            true,
            "exec-11115656565656565656565656565660",
            "attempt-21115656565656565656565656565660",
        ),
        (
            "v3-staged-only-ready",
            String::new(),
            true,
            "exec-11115656565656565656565656565661",
            "attempt-21115656565656565656565656565661",
        ),
    ] {
        let spec = if spec.is_empty() {
            let task_id = TaskId::parse(task).unwrap();
            let attempt_id = AttemptId::parse(attempt).unwrap();
            fresh_v3_task_fixture(&task_id, &attempt_id, 45, '6')
                .await
                .2
                .workflow_spec_json
                .unwrap()
        } else {
            spec
        };
        exercise_legacy_or_staged_terminal_replay_requires_v3_admission(
            &MemoryTaskStore::new(),
            &format!("memory-{case}"),
            spec.clone(),
            staged_rows,
            case.ends_with("ready"),
            task,
            attempt,
        )
        .await;
        exercise_legacy_or_staged_terminal_replay_requires_v3_admission(
            &SqliteStore::open_in_memory().unwrap(),
            &format!("sqlite-{case}"),
            spec,
            staged_rows,
            case.ends_with("ready"),
            task,
            attempt,
        )
        .await;
    }
}

#[tokio::test]
async fn memory_and_sqlite_v3_resource_flights_are_globally_unique() {
    exercise_v3_resource_flights_are_globally_unique(&MemoryTaskStore::new()).await;
    exercise_v3_resource_flights_are_globally_unique(&SqliteStore::open_in_memory().unwrap()).await;
}

#[tokio::test]
async fn sqlite_v3_terminal_cas_reopen_replays_exact_pending_projection() {
    use bridge_core::task_store::DetachedTerminalCas;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("v3-cas.sqlite");
    let attempt = AttemptId::parse("attempt-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee").unwrap();
    let task = TaskId::parse("exec-ffffffffffffffffffffffffffffffff").unwrap();
    let (locator, reservation, record) = fresh_v3_task_fixture(&task, &attempt, 40, 'f').await;
    let terminal = v3_terminal();
    let op = bridge_core::ids::OperationId::parse("op-v3-reopen-cas").unwrap();
    let seq = {
        let store = SqliteStore::open_shared_history(&path).unwrap();
        store
            .create_with_attempt_locator_and_v3_reservation(&record, &locator, &reservation)
            .await
            .unwrap();
        match store
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("persisted"),
                None,
                terminal.completed_ms,
                &terminal,
            )
            .await
            .unwrap()
        {
            DetachedTerminalCas::Applied { seq } => seq,
            other => panic!("first CAS must apply: {other:?}"),
        }
    };
    let reopened = SqliteStore::open_shared_history(&path).unwrap();
    assert_eq!(
        reopened.get_attempt_locator(&task).await.unwrap(),
        Some(locator)
    );
    let pending = reopened
        .pending_terminal_projection(&task)
        .await
        .unwrap()
        .expect("pending terminal projection must survive reopen");
    assert_eq!(pending.attempt_id, attempt);
    assert_eq!(pending.terminal_seq, seq);
    assert_eq!(pending.terminal, terminal);
    assert_eq!(
        reopened
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("persisted"),
                None,
                terminal.completed_ms,
                &terminal,
            )
            .await
            .unwrap(),
        DetachedTerminalCas::Replayed { seq }
    );
    assert_eq!(reopened.journal_from(&task, -1).await.unwrap().len(), 0);
    reopened
        .mark_terminal_projection_ready(&task, &attempt)
        .await
        .unwrap();
    assert_eq!(reopened.journal_from(&task, -1).await.unwrap().len(), 1);
    assert_eq!(
        reopened
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("persisted"),
                None,
                terminal.completed_ms,
                &terminal,
            )
            .await
            .unwrap(),
        DetachedTerminalCas::Replayed { seq }
    );
    assert_eq!(reopened.journal_from(&task, -1).await.unwrap().len(), 1);
    let mut changed = terminal.clone();
    changed.final_message = "absent".into();
    assert_eq!(
        reopened
            .compare_set_detached_terminal_v3(
                &task,
                &attempt,
                &op,
                TaskRecordStatus::Completed,
                Some("persisted"),
                None,
                changed.completed_ms,
                &changed,
            )
            .await
            .unwrap(),
        DetachedTerminalCas::Conflict
    );
    assert_eq!(reopened.journal_from(&task, -1).await.unwrap().len(), 1);
}

fn ctx(turn: &str, attempt: u32) -> TurnContext {
    TurnContext {
        turn_id: TurnId::parse(turn).unwrap(),
        session_id: ContextId::parse("ctx-1").unwrap(),
        task_id: Some(TaskId::parse("task-1").unwrap()),
        workflow: Some("code-review".to_string()),
        node: Some("reviewer".to_string()),
        attempt,
        agent: "codex".to_string(),
        model: Some("gpt-5.5".to_string()),
        effort: Some("high".to_string()),
        mode: Some("default".to_string()),
        prompt_id: Some("prompt/eval".to_string()),
        traceparent: TraceParent::parse_header_value(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ),
    }
}

fn ctx_for(turn: &str, session: &str, task: &str, completed_attempt: u32) -> TurnContext {
    TurnContext {
        turn_id: TurnId::parse(turn).unwrap(),
        session_id: ContextId::parse(session).unwrap(),
        task_id: Some(TaskId::parse(task).unwrap()),
        workflow: Some("code-review".to_string()),
        node: Some("reviewer".to_string()),
        attempt: completed_attempt,
        agent: "codex".to_string(),
        model: Some("gpt-5.5".to_string()),
        effort: Some("high".to_string()),
        mode: Some("default".to_string()),
        prompt_id: Some("prompt/eval".to_string()),
        traceparent: TraceParent::parse_header_value(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ),
    }
}

fn sqlite_harvest_raw_record(
    audit_id: &str,
    task_id: &str,
    run_id: &str,
    node_id: &str,
    attempt_id: u32,
    turn_id: &str,
    raw_body: &str,
) -> bridge_core::harvest::HarvestRawRecordV1 {
    bridge_core::harvest::HarvestRawRecordV1 {
        schema_version: bridge_core::harvest::HARVEST_SCHEMA_VERSION,
        audit_id: audit_id.to_string(),
        task_id: task_id.to_string(),
        run_id: run_id.to_string(),
        node_id: node_id.to_string(),
        attempt_id,
        turn_id: turn_id.to_string(),
        backend_id: "codex".to_string(),
        producer_id: "codex:model".to_string(),
        declared_capability: bridge_core::attestation::PrefixAttestationCapability::unsupported(
            bridge_core::attestation::CapabilityUnavailableReason::BackendDeclaredIncapable,
        ),
        raw_body: raw_body.to_string(),
        raw_len_bytes: raw_body.len() as u64,
        raw_body_sha256: [1_u8; 32],
        prefix_attestation: bridge_core::attestation::PrefixAttestationStatus::unavailable(
            "codex:model",
            turn_id,
            bridge_core::attestation::NoAttestationReason::BackendDeclaredIncapable,
        ),
        provenance_sha256: [2_u8; 32],
    }
}

fn sqlite_harvest_decision(
    raw: &bridge_core::harvest::HarvestRawRecordV1,
    decision: bridge_core::harvest::HarvestDecision,
) -> bridge_core::harvest::HarvestSanitizationDecisionV1 {
    bridge_core::harvest::HarvestSanitizationDecisionV1 {
        schema_version: bridge_core::harvest::HARVEST_SCHEMA_VERSION,
        audit_id: raw.audit_id.clone(),
        mode: bridge_core::attestation::HarvestSanitizationMode::AttestedPrefixV1,
        decision,
        reason: None,
        node_id: raw.node_id.clone(),
        producer_id: raw.producer_id.clone(),
        issuer_id: None,
        raw_body_sha256: raw.raw_body_sha256,
        effective_body_sha256: [3_u8; 32],
        raw_len_bytes: raw.raw_len_bytes,
        effective_len_bytes: raw.raw_len_bytes,
        cut_byte_offset: None,
        provenance_sha256: raw.provenance_sha256,
        suspicious_threshold_percent: bridge_core::harvest::SUSPICIOUS_THRESHOLD_PERCENT,
    }
}

#[tokio::test]
async fn sqlite_harvest_audit_retries_are_idempotent_and_queryable() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 55)).unwrap();
    let raw = sqlite_harvest_raw_record(
        "apc1_sqlite_001",
        "task-harvest",
        "run-harvest",
        "node-a",
        0,
        "turn-harvest",
        "deliverable",
    );
    let decision = sqlite_harvest_decision(
        &raw,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation,
    );

    assert_eq!(
        bridge_core::harvest::HarvestAuditStore::commit_bundle(
            &store,
            raw.clone(),
            decision.clone()
        )
        .await
        .unwrap(),
        bridge_core::harvest::HarvestAuditCommit::Inserted
    );
    assert_eq!(
        bridge_core::harvest::HarvestAuditStore::commit_bundle(
            &store,
            raw.clone(),
            decision.clone()
        )
        .await
        .unwrap(),
        bridge_core::harvest::HarvestAuditCommit::AlreadyPresentIdentical
    );

    let by_id = bridge_core::harvest::HarvestAuditStore::get_by_audit_id(&store, "apc1_sqlite_001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(by_id.created_at_ms, 55);
    assert_eq!(by_id.raw, raw);
    assert_eq!(by_id.decision, decision);

    let by_attempt = bridge_core::harvest::HarvestAuditStore::get_by_attempt_key(
        &store,
        "run-harvest",
        "node-a",
        0,
        "turn-harvest",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(by_attempt.raw.audit_id, "apc1_sqlite_001");
}

#[tokio::test]
async fn sqlite_harvest_audit_rejects_attempt_rewrite_and_lists_by_task() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 55)).unwrap();
    let raw = sqlite_harvest_raw_record(
        "apc1_sqlite_001",
        "task-harvest",
        "run-harvest",
        "node-a",
        0,
        "turn-harvest",
        "deliverable",
    );
    let decision = sqlite_harvest_decision(
        &raw,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation,
    );
    bridge_core::harvest::HarvestAuditStore::commit_bundle(&store, raw, decision)
        .await
        .unwrap();

    let second = sqlite_harvest_raw_record(
        "apc1_sqlite_002",
        "task-harvest",
        "run-harvest-resume",
        "node-b",
        0,
        "turn-harvest-b",
        "second deliverable",
    );
    let second_decision = sqlite_harvest_decision(
        &second,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation,
    );
    bridge_core::harvest::HarvestAuditStore::commit_bundle(&store, second, second_decision)
        .await
        .unwrap();

    let rewritten = sqlite_harvest_raw_record(
        "apc1_sqlite_003",
        "task-harvest",
        "run-harvest",
        "node-a",
        0,
        "turn-harvest",
        "rewritten deliverable",
    );
    let rewritten_decision = sqlite_harvest_decision(
        &rewritten,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation,
    );
    let err = bridge_core::harvest::HarvestAuditStore::commit_bundle(
        &store,
        rewritten,
        rewritten_decision,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        bridge_core::harvest::HarvestAuditStoreError::IntegrityConflict { audit_id }
            if audit_id == "apc1_sqlite_003"
    ));

    let rows =
        bridge_core::harvest::HarvestAuditStore::list_by_task_id(&store, "task-harvest", None, 10)
            .await
            .unwrap();
    assert_eq!(
        rows.iter()
            .map(|bundle| (bundle.raw.audit_id.as_str(), bundle.raw.run_id.as_str()))
            .collect::<Vec<_>>(),
        [
            ("apc1_sqlite_001", "run-harvest"),
            ("apc1_sqlite_002", "run-harvest-resume"),
        ]
    );

    let rows = bridge_core::harvest::HarvestAuditStore::list_by_task_id(
        &store,
        "task-harvest",
        Some("apc1_sqlite_001"),
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        rows.iter()
            .map(|bundle| bundle.raw.audit_id.as_str())
            .collect::<Vec<_>>(),
        ["apc1_sqlite_002"]
    );

    let rows = bridge_core::harvest::HarvestAuditStore::list_by_task_id(
        &store,
        "task-harvest",
        Some("apc1_missing"),
        10,
    )
    .await
    .unwrap();
    assert!(rows.is_empty());
}

/// §9.4 / §15.2 "checked SQLite integer conversion" (MINOR 6): a u64
/// above i64::MAX must be a checked persistence failure — never a wrap —
/// and the failed commit must leave no rows behind (the completion-facing
/// error then blocks the node per §9.6).
#[tokio::test]
async fn sqlite_harvest_u64_above_i64_max_is_persistence_error_and_inserts_nothing() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 55)).unwrap();
    let mut raw = sqlite_harvest_raw_record(
        "apc1_overflow",
        "task-overflow",
        "run-overflow",
        "node-a",
        0,
        "turn-overflow",
        "deliverable",
    );
    raw.raw_len_bytes = u64::MAX;
    let decision = sqlite_harvest_decision(
        &raw,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation,
    );

    let err = bridge_core::harvest::HarvestAuditStore::commit_bundle(&store, raw, decision)
        .await
        .unwrap_err();
    assert!(
        matches!(
            &err,
            bridge_core::harvest::HarvestAuditStoreError::Encoding(message)
                if message.contains("exceeds SQLite INTEGER range")
        ),
        "expected checked-conversion encoding failure, got {err:?}"
    );
    assert!(
        bridge_core::harvest::HarvestAuditStore::get_by_audit_id(&store, "apc1_overflow")
            .await
            .unwrap()
            .is_none()
    );

    // Same checked conversion on the decision-only u64 field.
    let mut raw = sqlite_harvest_raw_record(
        "apc1_overflow_cut",
        "task-overflow",
        "run-overflow",
        "node-b",
        0,
        "turn-overflow-b",
        "deliverable",
    );
    raw.prefix_attestation = bridge_core::attestation::PrefixAttestationStatus::unavailable(
        "codex:model",
        "turn-overflow-b",
        bridge_core::attestation::NoAttestationReason::BackendDeclaredIncapable,
    );
    let mut decision =
        sqlite_harvest_decision(&raw, bridge_core::harvest::HarvestDecision::CutAttested);
    decision.cut_byte_offset = Some(u64::MAX);
    let err = bridge_core::harvest::HarvestAuditStore::commit_bundle(&store, raw, decision)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        bridge_core::harvest::HarvestAuditStoreError::Encoding(_)
    ));
    assert!(
        bridge_core::harvest::HarvestAuditStore::get_by_audit_id(&store, "apc1_overflow_cut")
            .await
            .unwrap()
            .is_none()
    );
}

/// §9.3 "commit_bundle is one transaction" / §15.2 "raw/decision
/// atomicity" (MINOR 6): a decision-row failure AFTER the raw insert must
/// roll the raw row back — no half bundle survives.
#[tokio::test]
async fn sqlite_harvest_commit_is_atomic_no_raw_row_survives_decision_failure() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 55)).unwrap();
    let raw = sqlite_harvest_raw_record(
        "apc1_atomic",
        "task-atomic",
        "run-atomic",
        "node-a",
        0,
        "turn-atomic",
        "deliverable",
    );
    let mut decision = sqlite_harvest_decision(
        &raw,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation,
    );
    // Passes shape validation and the raw insert; violates the decision
    // table's CHECK (suspicious_threshold_percent = 90) at insert time.
    decision.suspicious_threshold_percent = 89;

    let err = bridge_core::harvest::HarvestAuditStore::commit_bundle(&store, raw, decision)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        bridge_core::harvest::HarvestAuditStoreError::Persistence(_)
    ));

    let raw_rows: i64 = {
        let conn = store.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM harvest_raw_records_v1 WHERE audit_id='apc1_atomic'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        raw_rows, 0,
        "failed decision insert must roll back the raw row"
    );
    assert!(
        bridge_core::harvest::HarvestAuditStore::get_by_audit_id(&store, "apc1_atomic")
            .await
            .unwrap()
            .is_none()
    );
}

/// §9.4 DDL / §15.2 "foreign-key and uniqueness constraints" (MINOR 6):
/// the schema itself must enforce decision→raw referential integrity
/// (with PRAGMA foreign_keys actually ON) and the attempt-key uniqueness.
#[tokio::test]
async fn sqlite_harvest_ddl_enforces_foreign_key_and_attempt_uniqueness() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 55)).unwrap();
    assert!(store.foreign_keys_on().unwrap());

    let raw = sqlite_harvest_raw_record(
        "apc1_ddl",
        "task-ddl",
        "run-ddl",
        "node-a",
        0,
        "turn-ddl",
        "deliverable",
    );
    let decision = sqlite_harvest_decision(
        &raw,
        bridge_core::harvest::HarvestDecision::KeptNoAttestation,
    );
    bridge_core::harvest::HarvestAuditStore::commit_bundle(&store, raw, decision)
        .await
        .unwrap();

    let conn = store.conn.lock().unwrap();
    // Decision row whose audit_id has no raw row: FK violation.
    let fk_err = conn
        .execute(
            "INSERT INTO harvest_sanitization_decisions_v1(
                    audit_id, mode, decision, reason, node_id, producer_id, issuer_id,
                    raw_body_sha256, effective_body_sha256, raw_len_bytes,
                    effective_len_bytes, cut_byte_offset, provenance_sha256,
                    suspicious_threshold_percent, created_at_ms
                 ) VALUES('apc1_orphan', 'off', 'kept_off', NULL, 'node-a', 'p', NULL,
                          zeroblob(32), zeroblob(32), 1, 1, NULL, zeroblob(32), 90, 55)",
            [],
        )
        .unwrap_err();
    assert!(
        fk_err.to_string().to_lowercase().contains("foreign key"),
        "orphan decision insert must fail the FK constraint, got {fk_err}"
    );

    // Second raw row reusing the (run_id, node_id, attempt_id, turn_id)
    // attempt key under a different audit_id: UNIQUE violation.
    let unique_err = conn
        .execute(
            "INSERT INTO harvest_raw_records_v1(
                    audit_id, task_id, run_id, node_id, attempt_id, turn_id, backend_id,
                    producer_id, declared_capability_json, raw_body, raw_len_bytes,
                    raw_body_sha256, prefix_attestation_json, provenance_sha256, created_at_ms
                 ) VALUES('apc1_ddl_dup', 'task-ddl', 'run-ddl', 'node-a', 0, 'turn-ddl',
                          'codex', 'p', '{}', 'body', 4, zeroblob(32), '{}', zeroblob(32), 55)",
            [],
        )
        .unwrap_err();
    assert!(
        unique_err.to_string().to_lowercase().contains("unique"),
        "duplicate attempt key must fail the UNIQUE constraint, got {unique_err}"
    );
}

fn sqlite_usage(input: u64, output: u64, at_ms: i64) -> UsageSnapshot {
    UsageSnapshot {
        used: None,
        size: None,
        cost: Some(UsageCost {
            amount: 0.42,
            currency: "USD".to_string(),
        }),
        terminal: Some(TerminalUsage {
            total_tokens: input + output,
            input_tokens: Some(input),
            output_tokens: Some(output),
            thought_tokens: Some(1),
            cached_read_tokens: Some(2),
            cached_write_tokens: Some(3),
        }),
        at_ms,
    }
}

fn sqlite_finished(ctx: TurnContext, completed_ms: i64) -> TurnLogFinished {
    TurnLogFinished {
        ctx,
        started_ms: completed_ms - 10,
        completed_ms,
        latency: std::time::Duration::from_millis(10),
        ttft: None,
        outcome: TurnOutcome::Success,
    }
}

async fn write_sqlite_turn(
    store: &SqliteStore,
    ctx: TurnContext,
    completed_ms: i64,
    input: u64,
    output: u64,
    cost: Option<(&str, f64)>,
) {
    store
        .upsert_turn_finished(&TurnLogFinished {
            ctx: ctx.clone(),
            started_ms: completed_ms - 10,
            completed_ms,
            latency: std::time::Duration::from_millis(10),
            ttft: Some(std::time::Duration::from_millis(2)),
            outcome: TurnOutcome::Success,
        })
        .await
        .unwrap();
    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx,
            finalization: TurnUsageFinalization::Usage(UsageSnapshot {
                used: None,
                size: None,
                cost: cost.map(|(currency, amount)| UsageCost {
                    amount,
                    currency: currency.to_string(),
                }),
                terminal: Some(TerminalUsage {
                    total_tokens: 999,
                    input_tokens: Some(input),
                    output_tokens: Some(output),
                    thought_tokens: Some(1),
                    cached_read_tokens: Some(2),
                    cached_write_tokens: None,
                }),
                at_ms: completed_ms,
            }),
        })
        .await
        .unwrap();
}

fn sample_batch(bid: &BatchId, status: BatchStatus, total: u32, ms: i64) -> BatchRecord {
    BatchRecord {
        id: bid.clone(),
        workflow: "code-review".into(),
        concurrency: 2,
        total,
        status,
        items_json: r#"{"v":1,"items":[]}"#.into(),
        error: None,
        created_ms: ms,
        updated_ms: ms,
    }
}

fn batch_child_record(tid: &TaskId, bid: &BatchId, item: &str) -> TaskRecord {
    TaskRecord {
        id: tid.clone(),
        workflow: "code-review".into(),
        status: TaskRecordStatus::Working,
        result: None,
        error: None,
        created_ms: 0,
        updated_ms: 0,
        last_artifact_ms: None,
        input: "DIFF".into(),
        workflow_spec_json: Some(r#"{"v":1,"nodes":[]}"#.into()),
        resume_attempts: 0,
        session_cwd: None,
        batch_id: Some(bid.clone()),
        item_id: Some(item.to_string()),
        artifacts_purged_at: None,
    }
}

#[tokio::test]
async fn sqlite_usage_finalized_some_updates_usage_and_barrier_atomically() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 12_345)).unwrap();
    let ctx = ctx_for("sqlite-final-usage", "ctx-final-usage", "task-1", 0);
    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 200))
        .await
        .unwrap();

    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: ctx.clone(),
            finalization: TurnUsageFinalization::Usage(sqlite_usage(5, 7, 1)),
        })
        .await
        .unwrap();

    let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
    assert_eq!(row.input_tokens, Some(5));
    assert_eq!(row.output_tokens, Some(7));
    assert_eq!(row.cost_amount, Some(0.42));
    assert_eq!(row.usage_finalized_ms, Some(12_345));
    assert_eq!(row.usage_finalization_kind, "usage");
}

#[tokio::test]
async fn sqlite_usage_finalization_uses_persistence_time_not_old_event_time() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 86_400_001)).unwrap();
    let ctx = ctx_for("sqlite-persist-time", "ctx-persist-time", "task-1", 0);
    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 200))
        .await
        .unwrap();

    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: ctx.clone(),
            finalization: TurnUsageFinalization::Usage(sqlite_usage(5, 7, 1)),
        })
        .await
        .unwrap();

    let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
    assert_eq!(row.usage_finalized_ms, Some(86_400_001));
    assert_ne!(row.usage_finalized_ms, Some(1));
}

#[tokio::test]
async fn sqlite_usage_finalized_none_sets_no_usage_barrier() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 12_346)).unwrap();
    let ctx = ctx_for("sqlite-final-none", "ctx-final-none", "task-1", 0);
    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 200))
        .await
        .unwrap();

    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: ctx.clone(),
            finalization: TurnUsageFinalization::NoUsage,
        })
        .await
        .unwrap();

    let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
    assert_eq!(row.input_tokens, None);
    assert_eq!(row.cost_amount, None);
    assert_eq!(row.usage_finalized_ms, Some(12_346));
    assert_eq!(row.usage_finalization_kind, "no_usage");
}

#[tokio::test]
async fn sqlite_usage_finalization_invalid_clock_uses_never_eligible_timestamp() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 0)).unwrap();
    let ctx = ctx_for("sqlite-final-zero", "ctx-final-zero", "task-1", 0);
    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 200))
        .await
        .unwrap();

    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: ctx.clone(),
            finalization: TurnUsageFinalization::NoUsage,
        })
        .await
        .unwrap();

    let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
    assert_eq!(row.usage_finalized_ms, Some(RETENTION_NEVER_ELIGIBLE_MS));
    assert_ne!(row.usage_finalized_ms, Some(0));
}

#[tokio::test]
async fn sqlite_no_usage_finalization_rejects_existing_usage_columns() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 12_347)).unwrap();
    let ctx = ctx_for(
        "sqlite-final-contradict",
        "ctx-final-contradict",
        "task-1",
        0,
    );
    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 200))
        .await
        .unwrap();
    {
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "UPDATE turn_log SET input_tokens=1 WHERE turn_id=?1",
            rusqlite::params![ctx.turn_id.as_str()],
        )
        .unwrap();
    }

    assert!(store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: ctx.clone(),
            finalization: TurnUsageFinalization::NoUsage,
        })
        .await
        .is_err());
    let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
    assert_eq!(row.input_tokens, Some(1));
    assert_eq!(row.usage_finalized_ms, None);
    assert_eq!(row.usage_finalization_kind, "pending");
}

#[tokio::test]
async fn sqlite_turn_finished_upsert_does_not_clear_finalization() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 12_348)).unwrap();
    let ctx = ctx_for("sqlite-final-replay", "ctx-final-replay", "task-1", 0);
    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 200))
        .await
        .unwrap();
    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: ctx.clone(),
            finalization: TurnUsageFinalization::NoUsage,
        })
        .await
        .unwrap();

    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 250))
        .await
        .unwrap();
    let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
    assert_eq!(row.usage_finalized_ms, Some(12_348));
    assert_eq!(row.usage_finalization_kind, "no_usage");
}

#[tokio::test]
async fn sqlite_turn_finished_task_linked_bumps_artifact_recency() {
    let store = SqliteStore::open_in_memory_with_clock(Arc::new(|| 50_000)).unwrap();
    let task = TaskId::parse("task-recency-finish").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();
    let ctx = ctx_for(
        "sqlite-recency-finish",
        "ctx-recency-finish",
        task.as_str(),
        0,
    );

    store
        .upsert_turn_finished(&sqlite_finished(ctx, 200))
        .await
        .unwrap();

    let row = store.get(&task).await.unwrap().unwrap();
    assert_eq!(row.last_artifact_ms, Some(50_000));
}

#[tokio::test]
async fn sqlite_finalize_turn_usage_task_linked_bumps_artifact_recency() {
    let clock = Arc::new(AtomicI64::new(60_000));
    let store = SqliteStore::open_in_memory_with_clock({
        let clock = Arc::clone(&clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    })
    .unwrap();
    let task = TaskId::parse("task-recency-finalize").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();
    let ctx = ctx_for(
        "sqlite-recency-finalize",
        "ctx-recency-finalize",
        task.as_str(),
        0,
    );
    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 200))
        .await
        .unwrap();
    clock.store(70_000, Ordering::SeqCst);

    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx,
            finalization: TurnUsageFinalization::NoUsage,
        })
        .await
        .unwrap();

    let row = store.get(&task).await.unwrap().unwrap();
    assert_eq!(row.last_artifact_ms, Some(70_000));
}

async fn finish_for_finalization<S: TaskStore + ?Sized>(store: &S, ctx: &TurnContext) {
    store
        .upsert_turn_finished(&sqlite_finished(ctx.clone(), 200))
        .await
        .unwrap();
}

async fn parity_turn_row(
    memory: &MemoryTaskStore,
    sqlite: &SqliteStore,
    turn: &TurnId,
) -> bridge_core::task_store::TurnLogRow {
    let memory_row = memory.turn_log_row(turn).await.unwrap().unwrap();
    let sqlite_row = sqlite.turn_log_row(turn).await.unwrap().unwrap();
    assert_eq!(memory_row, sqlite_row);
    memory_row
}

async fn finalize_both(
    memory: &MemoryTaskStore,
    sqlite: &SqliteStore,
    row: &TurnLogFinalized,
) -> (Result<(), BridgeError>, Result<(), BridgeError>) {
    (
        memory.finalize_turn_usage(row).await,
        sqlite.finalize_turn_usage(row).await,
    )
}

#[tokio::test]
async fn memory_finalization_matches_sqlite() {
    let clock = Arc::new(AtomicI64::new(88_000));
    let memory = MemoryTaskStore::with_clock({
        let clock = Arc::clone(&clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    });
    let sqlite = SqliteStore::open_in_memory_with_clock({
        let clock = Arc::clone(&clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    })
    .unwrap();

    // Usage finalization persists all usage fields at storage time, not event time.
    let usage_ctx = ctx_for("parity-usage", "ctx-final-parity", "task-1", 0);
    finish_for_finalization(&memory, &usage_ctx).await;
    finish_for_finalization(&sqlite, &usage_ctx).await;
    let usage = TurnLogFinalized {
        ctx: usage_ctx.clone(),
        finalization: TurnUsageFinalization::Usage(sqlite_usage(3, 4, 1)),
    };
    let (memory_result, sqlite_result) = finalize_both(&memory, &sqlite, &usage).await;
    assert!(memory_result.is_ok() && sqlite_result.is_ok());
    let first_usage_row = parity_turn_row(&memory, &sqlite, &usage_ctx.turn_id).await;
    assert_eq!(first_usage_row.input_tokens, Some(3));
    assert_eq!(first_usage_row.output_tokens, Some(4));
    assert_eq!(first_usage_row.usage_finalized_ms, Some(88_000));
    assert_ne!(first_usage_row.usage_finalized_ms, Some(1));
    assert_eq!(first_usage_row.usage_finalization_kind, "usage");

    // A same-kind duplicate is idempotent: later storage time and payload do not overwrite.
    clock.store(88_100, Ordering::SeqCst);
    let duplicate_usage = TurnLogFinalized {
        ctx: usage_ctx.clone(),
        finalization: TurnUsageFinalization::Usage(sqlite_usage(30, 40, 2)),
    };
    let (memory_result, sqlite_result) = finalize_both(&memory, &sqlite, &duplicate_usage).await;
    assert!(memory_result.is_ok() && sqlite_result.is_ok());
    let duplicate_usage_row = parity_turn_row(&memory, &sqlite, &usage_ctx.turn_id).await;
    assert_eq!(duplicate_usage_row, first_usage_row);

    // A contradictory finalization kind is rejected without changing the stored usage row.
    let contradictory = TurnLogFinalized {
        ctx: usage_ctx.clone(),
        finalization: TurnUsageFinalization::NoUsage,
    };
    let (memory_result, sqlite_result) = finalize_both(&memory, &sqlite, &contradictory).await;
    assert!(memory_result.is_err() && sqlite_result.is_err());
    assert_eq!(
        parity_turn_row(&memory, &sqlite, &usage_ctx.turn_id).await,
        first_usage_row
    );

    // Explicit no-usage and its duplicate have the same barrier semantics.
    clock.store(89_000, Ordering::SeqCst);
    let no_usage_ctx = ctx_for("parity-no-usage", "ctx-final-parity", "task-1", 0);
    finish_for_finalization(&memory, &no_usage_ctx).await;
    finish_for_finalization(&sqlite, &no_usage_ctx).await;
    let no_usage = TurnLogFinalized {
        ctx: no_usage_ctx.clone(),
        finalization: TurnUsageFinalization::NoUsage,
    };
    let (memory_result, sqlite_result) = finalize_both(&memory, &sqlite, &no_usage).await;
    assert!(memory_result.is_ok() && sqlite_result.is_ok());
    let first_no_usage_row = parity_turn_row(&memory, &sqlite, &no_usage_ctx.turn_id).await;
    assert_eq!(first_no_usage_row.input_tokens, None);
    assert_eq!(first_no_usage_row.cost_amount, None);
    assert_eq!(first_no_usage_row.usage_finalized_ms, Some(89_000));
    assert_eq!(first_no_usage_row.usage_finalization_kind, "no_usage");

    clock.store(89_100, Ordering::SeqCst);
    let (memory_result, sqlite_result) = finalize_both(&memory, &sqlite, &no_usage).await;
    assert!(memory_result.is_ok() && sqlite_result.is_ok());
    assert_eq!(
        parity_turn_row(&memory, &sqlite, &no_usage_ctx.turn_id).await,
        first_no_usage_row
    );

    // Unknown turns fail identically and do not synthesize rows.
    let unknown_ctx = ctx_for("parity-unknown", "ctx-final-parity", "task-1", 0);
    let unknown = TurnLogFinalized {
        ctx: unknown_ctx.clone(),
        finalization: TurnUsageFinalization::NoUsage,
    };
    let (memory_result, sqlite_result) = finalize_both(&memory, &sqlite, &unknown).await;
    assert!(memory_result.is_err() && sqlite_result.is_err());
    assert!(memory
        .turn_log_row(&unknown_ctx.turn_id)
        .await
        .unwrap()
        .is_none());
    assert!(sqlite
        .turn_log_row(&unknown_ctx.turn_id)
        .await
        .unwrap()
        .is_none());

    // An invalid zero clock and the explicit sentinel both fail closed to the sentinel.
    for (turn, clock_value) in [
        ("parity-invalid-clock", 0),
        ("parity-sentinel-clock", RETENTION_NEVER_ELIGIBLE_MS),
    ] {
        clock.store(clock_value, Ordering::SeqCst);
        let ctx = ctx_for(turn, "ctx-final-parity", "task-1", 0);
        finish_for_finalization(&memory, &ctx).await;
        finish_for_finalization(&sqlite, &ctx).await;
        let finalized = TurnLogFinalized {
            ctx: ctx.clone(),
            finalization: TurnUsageFinalization::NoUsage,
        };
        let (memory_result, sqlite_result) = finalize_both(&memory, &sqlite, &finalized).await;
        assert!(memory_result.is_ok() && sqlite_result.is_ok());
        let row = parity_turn_row(&memory, &sqlite, &ctx.turn_id).await;
        assert_eq!(row.usage_finalized_ms, Some(RETENTION_NEVER_ELIGIBLE_MS));
        assert_ne!(row.usage_finalized_ms, Some(0));
        assert_eq!(row.usage_finalization_kind, "no_usage");
    }
}

async fn assert_task_recency<S: TaskStore + ?Sized>(store: &S, task: &TaskId, expected_ms: i64) {
    assert_eq!(
        store.get(task).await.unwrap().unwrap().last_artifact_ms,
        Some(expected_ms),
        "unexpected storage-authored recency for {}",
        task.as_str()
    );
}

async fn assert_all_seven_writer_recencies<S: TaskStore + ?Sized>(
    store: &S,
    clock: &Arc<AtomicI64>,
) {
    const STALE_CALLER_MS: i64 = 1;

    let checkpoint_task = TaskId::parse("recency-legacy-checkpoint").unwrap();
    store
        .create(&trec(checkpoint_task.as_str(), STALE_CALLER_MS))
        .await
        .unwrap();
    clock.store(100_001, Ordering::SeqCst);
    store
        .put_node_checkpoint(
            &checkpoint_task,
            &bridge_core::ids::NodeId::parse("legacy-node").unwrap(),
            "checkpoint",
            true,
            STALE_CALLER_MS,
        )
        .await
        .unwrap();
    assert_task_recency(store, &checkpoint_task, 100_001).await;

    let start_task = TaskId::parse("recency-node-start").unwrap();
    store
        .create(&trec(start_task.as_str(), STALE_CALLER_MS))
        .await
        .unwrap();
    clock.store(100_002, Ordering::SeqCst);
    store
        .record_node_started(
            &start_task,
            &bridge_core::ids::NodeId::parse("started-node").unwrap(),
            &OperationId::parse("op-recency-node-start").unwrap(),
            STALE_CALLER_MS,
        )
        .await
        .unwrap();
    assert_task_recency(store, &start_task, 100_002).await;

    let sequenced_checkpoint_task = TaskId::parse("recency-sequenced-checkpoint").unwrap();
    store
        .create(&trec(sequenced_checkpoint_task.as_str(), STALE_CALLER_MS))
        .await
        .unwrap();
    clock.store(100_003, Ordering::SeqCst);
    store
        .put_node_checkpoint_sequenced(
            &sequenced_checkpoint_task,
            &bridge_core::ids::NodeId::parse("sequenced-node").unwrap(),
            &OperationId::parse("op-recency-sequenced-checkpoint").unwrap(),
            "checkpoint",
            true,
            STALE_CALLER_MS,
            None,
        )
        .await
        .unwrap();
    assert_task_recency(store, &sequenced_checkpoint_task, 100_003).await;

    let terminal_task = TaskId::parse("recency-terminal").unwrap();
    store
        .create(&trec(terminal_task.as_str(), STALE_CALLER_MS))
        .await
        .unwrap();
    clock.store(100_004, Ordering::SeqCst);
    store
        .set_terminal_sequenced(
            &terminal_task,
            &OperationId::parse("op-recency-terminal").unwrap(),
            TaskRecordStatus::Completed,
            Some("done"),
            None,
            STALE_CALLER_MS,
        )
        .await
        .unwrap();
    assert_task_recency(store, &terminal_task, 100_004).await;

    let rich_event_task = TaskId::parse("recency-rich-event").unwrap();
    store
        .create(&trec(rich_event_task.as_str(), STALE_CALLER_MS))
        .await
        .unwrap();
    clock.store(100_005, Ordering::SeqCst);
    store
        .record_event_sequenced(
            &rich_event_task,
            &OperationId::parse("op-recency-rich-event").unwrap(),
            STALE_CALLER_MS,
            bridge_core::orch::OrchEventKind::Plan { entries: vec![] },
        )
        .await
        .unwrap();
    assert_task_recency(store, &rich_event_task, 100_005).await;

    let finished_task = TaskId::parse("recency-turn-finished").unwrap();
    store
        .create(&trec(finished_task.as_str(), STALE_CALLER_MS))
        .await
        .unwrap();
    let finished_ctx = ctx_for(
        "recency-turn-finished-row",
        "ctx-recency-writers",
        finished_task.as_str(),
        0,
    );
    clock.store(100_006, Ordering::SeqCst);
    store
        .upsert_turn_finished(&sqlite_finished(finished_ctx, STALE_CALLER_MS))
        .await
        .unwrap();
    assert_task_recency(store, &finished_task, 100_006).await;

    let finalized_task = TaskId::parse("recency-turn-finalized").unwrap();
    store
        .create(&trec(finalized_task.as_str(), STALE_CALLER_MS))
        .await
        .unwrap();
    let finalized_ctx = ctx_for(
        "recency-turn-finalized-row",
        "ctx-recency-writers",
        finalized_task.as_str(),
        0,
    );
    clock.store(100_006, Ordering::SeqCst);
    store
        .upsert_turn_finished(&sqlite_finished(finalized_ctx.clone(), STALE_CALLER_MS))
        .await
        .unwrap();
    clock.store(100_007, Ordering::SeqCst);
    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: finalized_ctx,
            finalization: TurnUsageFinalization::Usage(sqlite_usage(1, 2, STALE_CALLER_MS)),
        })
        .await
        .unwrap();
    assert_task_recency(store, &finalized_task, 100_007).await;
}

#[tokio::test]
async fn storage_authored_recency_covers_all_seven_writer_families() {
    let memory_clock = Arc::new(AtomicI64::new(0));
    let memory = MemoryTaskStore::with_clock({
        let clock = Arc::clone(&memory_clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    });
    assert_all_seven_writer_recencies(&memory, &memory_clock).await;

    let sqlite_clock = Arc::new(AtomicI64::new(0));
    let sqlite = SqliteStore::open_in_memory_with_clock({
        let clock = Arc::clone(&sqlite_clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    })
    .unwrap();
    assert_all_seven_writer_recencies(&sqlite, &sqlite_clock).await;
}

#[tokio::test]
async fn sqlite_legacy_migration_is_ddl_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (
                    id TEXT PRIMARY KEY,
                    workflow TEXT NOT NULL,
                    status TEXT NOT NULL,
                    result TEXT,
                    error TEXT,
                    created_ms INTEGER NOT NULL,
                    updated_ms INTEGER NOT NULL,
                    input TEXT NOT NULL DEFAULT '',
                    workflow_spec_json TEXT,
                    resume_attempts INTEGER NOT NULL DEFAULT 0,
                    session_cwd TEXT,
                    last_event_seq INTEGER NOT NULL DEFAULT 0,
                    terminal_seq INTEGER,
                    journal_complete_from_birth INTEGER NOT NULL DEFAULT 0,
                    batch_id TEXT,
                    item_id TEXT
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
                    traceparent TEXT
                );
                INSERT INTO tasks(id, workflow, status, created_ms, updated_ms, input)
                VALUES('task-legacy', 'code-review', 'completed', 1, 2, 'input');
                INSERT INTO turn_log(
                    turn_id, session_id, task_id, workflow, node, attempt, agent,
                    completed_ms, outcome, input_tokens, output_tokens, cost_amount, cost_currency
                ) VALUES(
                    'turn-legacy', 'ctx-legacy', 'task-legacy', 'code-review', 'reviewer', 0,
                    'codex', 3, 'success', 5, 7, 0.42, 'USD'
                );",
        )
        .unwrap();
    }

    let store = SqliteStore::open(&path).unwrap();
    let conn = store.conn.lock().unwrap();
    let task_cols: (Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT last_artifact_ms, artifacts_purged_at FROM tasks WHERE id='task-legacy'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(task_cols, (None, None));
    let turn: LegacyTurnColumns = conn
        .query_row(
            "SELECT usage_finalized_ms, usage_finalization_kind, input_tokens, output_tokens,
                        cost_amount, cost_currency, task_id
                 FROM turn_log WHERE turn_id='turn-legacy'",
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
    assert_eq!(
        turn,
        (
            None,
            "pending".to_string(),
            Some(5),
            Some(7),
            Some(0.42),
            Some("USD".to_string()),
            Some("task-legacy".to_string())
        )
    );
}

#[tokio::test]
async fn sqlite_migration_idempotent_and_batch_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    {
        let _s = SqliteStore::open(&path).unwrap();
    }
    let s = SqliteStore::open(&path).unwrap();
    let bid = BatchId::parse("b1").unwrap();
    s.create_batch(&sample_batch(&bid, BatchStatus::Working, 2, 0))
        .await
        .unwrap();

    let got = s.get_batch(&bid).await.unwrap().unwrap();
    assert_eq!(got.total, 2);
    assert_eq!(got.status, BatchStatus::Working);
}

#[tokio::test]
async fn sqlite_claim_is_atomic_single_runner() {
    let s = SqliteStore::open_in_memory().unwrap();
    let bid = BatchId::parse("b1").unwrap();
    s.create_batch(&sample_batch(&bid, BatchStatus::Working, 1, 0))
        .await
        .unwrap();

    let a = s
        .claim_batch_child(
            &bid,
            "x",
            &batch_child_record(&TaskId::parse("t1").unwrap(), &bid, "x"),
        )
        .await
        .unwrap();
    let b = s
        .claim_batch_child(
            &bid,
            "x",
            &batch_child_record(&TaskId::parse("t2").unwrap(), &bid, "x"),
        )
        .await
        .unwrap();

    assert_eq!((a, b), (ChildClaim::Created, ChildClaim::ExistingWorking));
    let children = s.batch_children(&bid).await.unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].batch_id.as_ref(), Some(&bid));
    assert_eq!(children[0].item_id.as_deref(), Some("x"));
}

#[tokio::test]
async fn task_create_get_set_terminal_inmemory() {
    let s = SqliteStore::open_in_memory().unwrap();
    let id = TaskId::parse("t1").unwrap();
    s.create(&trec("t1", 1)).await.unwrap();
    assert_eq!(
        s.get(&id).await.unwrap().unwrap().status,
        TaskRecordStatus::Working
    );
    s.set_terminal(&id, TaskRecordStatus::Completed, Some("SYNTH"), None, 9)
        .await
        .unwrap();
    let got = s.get(&id).await.unwrap().unwrap();
    assert_eq!(got.status, TaskRecordStatus::Completed);
    assert_eq!(got.result.as_deref(), Some("SYNTH"));
    assert!(s.create(&trec("t1", 2)).await.is_err());
}

#[tokio::test]
async fn task_durable_across_reopen() {
    let dir = std::env::temp_dir().join(format!("a2a-w3a-dur-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("dur.db");
    {
        let s = SqliteStore::open(&path).unwrap();
        let id = TaskId::parse("keep").unwrap();
        s.create(&trec("keep", 1)).await.unwrap();
        s.set_terminal(&id, TaskRecordStatus::Completed, Some("R"), None, 2)
            .await
            .unwrap();
    }
    let s2 = SqliteStore::open(&path).unwrap();
    let got = s2
        .get(&TaskId::parse("keep").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.status, TaskRecordStatus::Completed);
    assert_eq!(got.result.as_deref(), Some("R"));
    drop(s2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn task_sweep_and_list_inmemory() {
    let s = SqliteStore::open_in_memory().unwrap();
    s.create(&trec("a", 1)).await.unwrap();
    s.create(&trec("b", 3)).await.unwrap();
    assert_eq!(s.list(10).await.unwrap()[0].id.as_str(), "b");
    let n = s.sweep_interrupted(99).await.unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        s.get(&TaskId::parse("a").unwrap())
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskRecordStatus::Interrupted
    );
}

#[tokio::test]
async fn peer_task_roundtrips() {
    let s = SqliteStore::open_in_memory().unwrap();
    let t = TaskId::parse("t").unwrap();
    assert!(s.peer_task_for(&t).await.unwrap().is_none());
    s.set_peer_task(&t, &PeerTaskId("p1".into())).await.unwrap();
    assert_eq!(
        s.peer_task_for(&t).await.unwrap().unwrap(),
        PeerTaskId("p1".into())
    );
}

#[tokio::test]
async fn early_cancel_latches() {
    let s = SqliteStore::open_in_memory().unwrap();
    let t = TaskId::parse("t").unwrap();
    assert!(!s.cancel_requested(&t).await.unwrap());
    s.request_cancel(&t).await.unwrap(); // before any peer id exists
    assert!(s.cancel_requested(&t).await.unwrap());
}

#[tokio::test]
async fn put_then_session_for_roundtrips() {
    let s = SqliteStore::open_in_memory().unwrap();
    let t = TaskId::parse("t").unwrap();
    let sid = SessionId::parse("sess").unwrap();
    s.put(&t, &sid).await.unwrap();
    assert_eq!(s.session_for(&t).await.unwrap().unwrap(), sid);
}

#[tokio::test]
async fn session_for_missing_is_none() {
    let s = SqliteStore::open_in_memory().unwrap();
    assert!(s
        .session_for(&TaskId::parse("nope").unwrap())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn pending_persists_then_clears_on_take() {
    let s = SqliteStore::open_in_memory().unwrap();
    let t = TaskId::parse("t").unwrap();
    s.put(&t, &SessionId::parse("sess").unwrap()).await.unwrap();
    s.put_pending(
        &t,
        &PendingRequest {
            request_id: "r1".into(),
            kind: PendingKind::Auth,
        },
    )
    .await
    .unwrap();
    let got = s.take_pending(&t).await.unwrap().unwrap();
    assert_eq!(got.request_id, "r1");
    assert!(matches!(got.kind, PendingKind::Auth));
    assert!(s.take_pending(&t).await.unwrap().is_none()); // cleared
}

#[tokio::test]
async fn put_pending_without_session_row_still_works() {
    // put_pending should upsert so a pending request can be stored even before put()
    let s = SqliteStore::open_in_memory().unwrap();
    let t = TaskId::parse("t2").unwrap();
    s.put_pending(
        &t,
        &PendingRequest {
            request_id: "r2".into(),
            kind: PendingKind::Permission,
        },
    )
    .await
    .unwrap();
    assert_eq!(s.take_pending(&t).await.unwrap().unwrap().request_id, "r2");
}

#[tokio::test]
async fn task_mode_roundtrips() {
    let s = SqliteStore::open_in_memory().unwrap();
    let t = TaskId::parse("t").unwrap();
    assert!(!s.is_fanout(&t).await.unwrap());
    s.set_fanout(&t).await.unwrap();
    assert!(s.is_fanout(&t).await.unwrap());
}

#[test]
fn second_open_same_path_fails_lock() {
    let dir = std::env::temp_dir().join(format!("a2a-w3a-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lock-test.db");
    let _first = SqliteStore::open(&path).expect("first open succeeds");
    let second = SqliteStore::open(&path);
    assert!(second.is_err(), "second open of a locked db must fail");
    drop(_first);
    assert!(SqliteStore::open(&path).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn open_refuses_missing_parent_without_namespace_effect() {
    let base = std::env::temp_dir().join(format!("a2a-store-mkdir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let path = base.join("nested").join("tasks.sqlite");
    assert!(!base.exists(), "parent dir must not pre-exist");
    let error = SqliteStore::open(&path).err().unwrap();
    assert_eq!(
        error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::ReadOnlyParent
    );
    assert!(!base.exists(), "refusal must not create the missing parent");
}

fn candidate_diagnostic(
    code: &str,
    summary: &str,
) -> Box<bridge_core::diagnostics::FailureDiagnostic> {
    use bridge_core::diagnostics::*;
    Box::new(
        FailureDiagnostic::build(
            FailureDiagnosticInput {
                failed_phase: DiagnosticPhase::PromptStart,
                last_completed_phase: Some(DiagnosticPhase::ConfigApply),
                class: DiagnosticFailureClass::QuotaExhausted,
                disposition: FailureDisposition::Fatal,
                code: code.into(),
                summary: summary.into(),
                causes: vec![summary.into()],
                stderr_observed: false,
                stderr_line_count: 0,
                stderr_scope: None,
                stderr_tail: None,
                stderr_redaction: None,
                retry_after_ms: None,
                reset_at_ms: None,
                prompt_may_have_been_accepted: false,
            },
            &DiagnosticRedactor::default(),
        )
        .unwrap(),
    )
}

async fn candidate_prerequisite_fixture() -> (
    tempfile::TempDir,
    SqliteStore,
    TaskId,
    NodeId,
    bridge_core::task_store::CandidateProgressV1,
) {
    candidate_prerequisite_fixture_mode(true).await
}

async fn candidate_prerequisite_fixture_mode(
    rejected: bool,
) -> (
    tempfile::TempDir,
    SqliteStore,
    TaskId,
    NodeId,
    bridge_core::task_store::CandidateProgressV1,
) {
    use bridge_core::{routing::*, task_store::*};
    let dir = tempfile::tempdir().unwrap();
    let owner = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = TaskId::parse(owner.execution_id.as_str()).unwrap();
    let node = NodeId::parse("candidate").unwrap();
    let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
    store
        .create_with_attempt_locator(
            &trec(task.as_str(), 1),
            &TaskAttemptLocator {
                identity: owner.clone(),
                telemetry_unavailable: None,
            },
        )
        .await
        .unwrap();
    let source = FallbackCandidateV1 {
        agent: AgentId::parse("a").unwrap(),
        model: "one".into(),
        posture: CandidatePostureV1 {
            cwd: dir.path().display().to_string(),
            session_cwd: dir.path().display().to_string(),
            ..Default::default()
        },
    };
    let mut target = source.clone();
    target.agent = AgentId::parse("b").unwrap();
    let chain = FrozenFallbackChainV1 {
        id: "chain".into(),
        source: source.clone(),
        causes: [FallbackCauseV1::QuotaExhausted].into(),
        steps: vec![target],
    };
    let mut progress =
        bridge_core::fallback_runtime::FrozenFallbackInvocationV1::freeze(vec![chain], source)
            .unwrap()
            .progress();
    store
        .put_candidate_progress_v1(&task, &node, None, &progress)
        .await
        .unwrap();
    let id = AttemptId::mint().unwrap().as_str().to_owned();
    store
        .start_usage_attempt_v1(&UsageAttemptV1 {
            id: id.clone(),
            attribution: bridge_core::accounting::UsageAttributionV1 {
                execution: Some(owner.execution_id.as_str().into()),
                run_attempt: Some(owner.attempt_id.as_str().into()),
                node: Some(node.as_str().into()),
                workflow: Some("code-review".into()),
                agent: "a".into(),
                effective_model: Some("one".into()),
                attempt_kind: "node".into(),
                ..Default::default()
            },
            started_ms: 1,
            utc_day: 0,
            dispatched: false,
            finalized: false,
            usage: Default::default(),
            cost_invalid: false,
        })
        .await
        .unwrap();
    for phase in [
        CandidatePhaseV1::Preparing,
        CandidatePhaseV1::Prepared,
        CandidatePhaseV1::PollFenced,
        CandidatePhaseV1::Polled,
    ] {
        let previous = progress.clone();
        if progress.visits.is_empty() {
            progress.visits.push(CandidateVisitV1 {
                position: 0,
                accounting_id: id.clone(),
                owner: owner.clone(),
                cold_context: ContextId::parse("cold-a").unwrap(),
                phase,
                rejection: None,
            });
        }
        progress.visits[0].phase = phase;
        store
            .put_candidate_progress_v1(&task, &node, Some(&previous), &progress)
            .await
            .unwrap();
    }
    store
        .update_usage_attempt_v1(&id, true, None, false)
        .await
        .unwrap();
    if rejected {
        let previous = progress.clone();
        progress.selected_chain = Some(0);
        progress.visits[0].rejection = Some(CandidateRejectionV1 {
            diagnostic: candidate_diagnostic("quota.first", "quota"),
            non_acceptance: true,
            no_effects: true,
            cleanup_complete: true,
            persistence_error: None,
            canceled: false,
        });
        store
            .put_candidate_progress_v1(&task, &node, Some(&previous), &progress)
            .await
            .unwrap();
    }
    (dir, store, task, node, progress)
}

#[tokio::test]
async fn workflow_candidate_accounting_integrity_before_preparation() {
    let (_dir, mut store, task, node, progress) = candidate_prerequisite_fixture().await;
    let id = &progress.visits[0].accounting_id;
    let original = store
        .with_usage_conn(|conn| {
            conn.query_row(
                "SELECT record_json FROM usage_attempts_v1 WHERE id=?1",
                [id],
                |r| r.get::<_, String>(0),
            )
            .map_err(|_| BridgeError::StoreFailure)
        })
        .unwrap();
    for corrupt in 0..9 {
        let mut row: UsageAttemptV1 = serde_json::from_str(&original).unwrap();
        match corrupt {
            0 => row.attribution.node = Some("wrong".into()),
            1 => row.attribution.agent = "b".into(),
            2 => row.attribution.effective_model = Some("wrong".into()),
            3 => row.attribution.run_attempt = Some(AttemptId::mint().unwrap().as_str().into()),
            4 => row.dispatched = false,
            5 => row.attribution.workflow = Some("wrong".into()),
            6 => row.id = AttemptId::mint().unwrap().as_str().into(),
            _ => {}
        }
        store
            .with_usage_conn(|conn| {
                conn.execute("DELETE FROM usage_attempts_v1 WHERE id=?1", [id])
                    .unwrap();
                if corrupt != 7 {
                    conn.execute(
                        "INSERT INTO usage_attempts_v1 VALUES(?1,?2)",
                        rusqlite::params![id, serde_json::to_string(&row).unwrap()],
                    )
                    .unwrap();
                }
                Ok(())
            })
            .unwrap();
        if corrupt == 8 {
            let mut conflicting = progress.clone();
            conflicting.visits[0].owner.attempt_id = AttemptId::mint().unwrap();
            store.conn.lock().unwrap().execute(
                    "UPDATE task_candidate_progress_v1 SET progress_json=?3 WHERE task_id=?1 AND node_id=?2",
                    rusqlite::params![task.as_str(), node.as_str(), serde_json::to_string(&conflicting).unwrap()],
                ).unwrap();
        }
        drop(store);
        store = SqliteStore::open(&_dir.path().join("progress.db")).unwrap();
        assert!(
            store.candidate_progress_v1(&task, &node).await.is_err(),
            "corruption {corrupt}"
        );
        let mut next = progress.clone();
        let mut successor = progress.visits[0].clone();
        successor.position = 1;
        successor.accounting_id = AttemptId::mint().unwrap().as_str().into();
        successor.cold_context = ContextId::parse("cold-b").unwrap();
        successor.phase = bridge_core::task_store::CandidatePhaseV1::Preparing;
        successor.rejection = None;
        next.visits.push(successor);
        assert!(store
            .put_candidate_progress_v1(&task, &node, Some(&progress), &next)
            .await
            .is_err());
    }
}

fn candidate_terminal_json(trigger: bool) -> (String, Option<String>) {
    let policy = trigger.then(|| PolicyTriggerV1 {
        schema_version: 1,
        id: ControlEventIdV1::for_attempt(&AttemptId::mint().unwrap(), 0),
        node: PolicyNodeRefV1::from_node_id(0, "candidate"),
        policy: FanOutPolicyNameV1::FailFast,
        grace_ms: None,
    });
    let terminal = NodeTerminalV1 {
        schema_version: 1,
        primary: if trigger {
            NodePrimaryDispositionV1::Failed
        } else {
            NodePrimaryDispositionV1::Completed
        },
        cleanup: NodeCleanupV1 {
            disposition: NodeCleanupDispositionV1::Complete,
            duration_ms: 3,
        },
        cause: None,
        prompt_may_have_been_accepted: true,
        degraded_ancestry: false,
        policy_trigger_id: policy.as_ref().map(|p| p.id.clone()),
    };
    (
        String::from_utf8(terminal.encode_canonical().unwrap()).unwrap(),
        policy.map(|p| String::from_utf8(p.encode_canonical().unwrap()).unwrap()),
    )
}

fn candidate_completed(
    progress: &bridge_core::task_store::CandidateProgressV1,
    ok: bool,
) -> bridge_core::task_store::CandidateProgressV1 {
    let mut next = progress.clone();
    next.terminal = Some(bridge_core::task_store::CandidateOutputV1 {
        output: "effective harvested output".into(),
        ok,
        usage: Some(UsageSnapshot {
            used: Some(7),
            size: Some(11),
            at_ms: 5,
            ..Default::default()
        }),
    });
    next
}

// Includes the publication's bytes and bookkeeping, so refusal/replay cannot
// silently rewrite its timestamp, operation, sequence, recency or start rows.
fn candidate_publication_bytes(store: &SqliteStore, task: &TaskId) -> Vec<String> {
    let conn = store.conn.lock().unwrap();
    ["SELECT json_array(last_event_seq,last_artifact_ms,policy_trigger_json) FROM tasks WHERE id=?1",
         "SELECT progress_json FROM task_candidate_progress_v1 WHERE task_id=?1 ORDER BY node_id",
         "SELECT json_array(node_id,output,ok,ts,seq,usage_json,terminal_json,policy_trigger_json) FROM task_node_checkpoints WHERE task_id=?1 ORDER BY node_id",
         "SELECT event_json FROM task_journal WHERE task_id=?1 ORDER BY seq",
         "SELECT json_array(node_id,seq,ts) FROM task_node_starts WHERE task_id=?1 ORDER BY node_id"]
            .into_iter().flat_map(|sql| {
                conn.prepare(sql).unwrap().query_map([task.as_str()], |r| r.get::<_, String>(0))
                    .unwrap().map(Result::unwrap).collect::<Vec<_>>()
            }).collect()
}

#[tokio::test]
async fn candidate_structured_reopen_and_exact_replay() {
    use bridge_core::task_store::CandidatePublicationV1::{Applied, Replayed};
    for trigger in [false, true] {
        let (dir, store, task, node, progress) = candidate_prerequisite_fixture_mode(trigger).await;
        let completed = candidate_completed(&progress, !trigger);
        let (terminal, policy) = candidate_terminal_json(trigger);
        let operation = OperationId::parse("structured-completion").unwrap();
        store
            .record_node_started(&task, &node, &operation, 4)
            .await
            .unwrap();
        assert_eq!(
            store
                .complete_candidate_v2(
                    &task,
                    &node,
                    &progress,
                    &completed,
                    &operation,
                    5,
                    Some(&terminal),
                    policy.as_deref()
                )
                .await
                .unwrap(),
            Applied
        );
        let original = candidate_publication_bytes(&store, &task);
        drop(store);
        let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
        assert_eq!(
            store.candidate_progress_v1(&task, &node).await.unwrap(),
            Some(completed.clone())
        );
        let checkpoints = store.node_checkpoints(&task).await.unwrap();
        let output = completed.terminal.as_ref().unwrap();
        assert_eq!(
            checkpoints,
            vec![(
                node.clone(),
                output.output.clone(),
                output.ok,
                output.usage.clone()
            )]
        );
        assert_eq!(
            store.node_terminal_evidence(&task).await.unwrap()[0].terminal_json,
            terminal
        );
        assert_eq!(
            store
                .workflow_task_evidence(&task)
                .await
                .unwrap()
                .policy_trigger_json,
            policy
        );
        let events = store.journal_from(&task, -1).await.unwrap();
        let finishes: Vec<_> = events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    bridge_core::orch::OrchEventKind::NodeFinished { .. }
                )
            })
            .collect();
        assert_eq!(finishes.len(), 1);
        let event = finishes[0];
        assert_eq!(event.ts_ms, 5);
        assert_eq!(event.operation_id, operation);
        assert!(
            matches!(&event.kind, bridge_core::orch::OrchEventKind::NodeFinished {
                node: n, output: text, ok, usage, terminal_json, policy_trigger_json,
            } if n == node.as_str() && text == &output.output && *ok == output.ok && usage == &output.usage
                && terminal_json.as_deref() == Some(terminal.as_str()) && policy_trigger_json == &policy)
        );
        {
            let conn = store.conn.lock().unwrap();
            let (checkpoint_terminal, checkpoint_trigger, seq): (String, Option<String>, i64) = conn.query_row(
                "SELECT terminal_json,policy_trigger_json,seq FROM task_node_checkpoints WHERE task_id=?1", [task.as_str()],
                |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
            assert_eq!(
                (checkpoint_terminal, checkpoint_trigger, seq),
                (terminal.clone(), policy.clone(), event.seq)
            );
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM task_node_starts WHERE task_id=?1",
                    [task.as_str()],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
        }
        // A later task policy belongs to another node and must not contaminate
        // this checkpoint's trigger-less replay (ordinary V2 semantics).
        if !trigger {
            let (_, later) = candidate_terminal_json(true);
            store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "UPDATE tasks SET policy_trigger_json=?2 WHERE id=?1",
                    rusqlite::params![task.as_str(), later],
                )
                .unwrap();
        }
        let before_replay = candidate_publication_bytes(&store, &task);
        assert_eq!(
            store
                .complete_candidate_v2(
                    &task,
                    &node,
                    &progress,
                    &completed,
                    &OperationId::parse("different-operation").unwrap(),
                    999,
                    Some(&terminal),
                    policy.as_deref()
                )
                .await
                .unwrap(),
            Replayed
        );
        assert_eq!(candidate_publication_bytes(&store, &task), before_replay);
        if trigger {
            assert_eq!(before_replay, original);
        }
    }
}

#[tokio::test]
async fn candidate_structured_conflicting_replay_refuses() {
    let (_dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
    let completed = candidate_completed(&progress, false);
    let (terminal, policy) = candidate_terminal_json(true);
    let operation = OperationId::parse("structured-completion").unwrap();
    store
        .complete_candidate_v2(
            &task,
            &node,
            &progress,
            &completed,
            &operation,
            5,
            Some(&terminal),
            policy.as_deref(),
        )
        .await
        .unwrap();
    let original = candidate_publication_bytes(&store, &task);
    for conflict in 0..7 {
        let mut next = completed.clone();
        let mut terminal = terminal.clone();
        let mut policy = policy.clone();
        match conflict {
            0 => next.terminal.as_mut().unwrap().output.push('!'),
            1 => next.terminal.as_mut().unwrap().usage.as_mut().unwrap().used = Some(8),
            2 => {
                let mut t = NodeTerminalV1::decode_canonical(terminal.as_bytes()).unwrap();
                t.degraded_ancestry = true;
                terminal = String::from_utf8(t.encode_canonical().unwrap()).unwrap();
            }
            3 => policy = None,
            4 => {
                let (_, other) = candidate_terminal_json(true);
                policy = other;
            }
            5 => next.terminal.as_mut().unwrap().usage = None,
            _ => next.terminal.as_mut().unwrap().ok = true,
        }
        assert!(
            store
                .complete_candidate_v2(
                    &task,
                    &node,
                    &progress,
                    &next,
                    &operation,
                    999,
                    Some(&terminal),
                    policy.as_deref()
                )
                .await
                .is_err(),
            "conflict {conflict}"
        );
        assert_eq!(candidate_publication_bytes(&store, &task), original);
    }
    assert!(
        store
            .complete_candidate_v1(&task, &node, &progress, &completed, &operation, 5)
            .await
            .is_err(),
        "legacy replay must not drop existing structured evidence"
    );
    assert_eq!(candidate_publication_bytes(&store, &task), original);
}

#[tokio::test]
async fn candidate_structured_transaction_failure_rolls_back() {
    for fault in [
        "BEFORE UPDATE OF policy_trigger_json ON tasks",
        "BEFORE INSERT ON task_node_checkpoints",
        "BEFORE INSERT ON task_journal",
        "BEFORE UPDATE ON task_candidate_progress_v1",
    ] {
        let (dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
        let completed = candidate_completed(&progress, false);
        let (terminal, policy) = candidate_terminal_json(true);
        let operation = OperationId::parse("structured-completion").unwrap();
        store
            .record_node_started(&task, &node, &operation, 4)
            .await
            .unwrap();
        let original = candidate_publication_bytes(&store, &task);
        store.conn.lock().unwrap().execute_batch(&format!(
                "CREATE TRIGGER fail_structured {fault} BEGIN SELECT RAISE(ABORT,'publication fault'); END;"
            )).unwrap();
        assert!(
            store
                .complete_candidate_v2(
                    &task,
                    &node,
                    &progress,
                    &completed,
                    &operation,
                    5,
                    Some(&terminal),
                    policy.as_deref()
                )
                .await
                .is_err(),
            "{fault}"
        );
        drop(store);
        let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
        assert_eq!(
            candidate_publication_bytes(&store, &task),
            original,
            "{fault}"
        );
        assert_eq!(
            store.candidate_progress_v1(&task, &node).await.unwrap(),
            Some(progress.clone())
        );
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_structured")
            .unwrap();
        store
            .complete_candidate_v2(
                &task,
                &node,
                &progress,
                &completed,
                &operation,
                5,
                Some(&terminal),
                policy.as_deref(),
            )
            .await
            .unwrap();
        assert_eq!(
            store.node_terminal_evidence(&task).await.unwrap()[0].terminal_json,
            terminal
        );
    }
}

#[tokio::test]
async fn candidate_structured_canonical_and_trigger_conflicts_refuse() {
    let (_dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
    let completed = candidate_completed(&progress, false);
    let (terminal, policy) = candidate_terminal_json(true);
    let operation = OperationId::parse("structured-completion").unwrap();
    let original = candidate_publication_bytes(&store, &task);
    let invalid_terminal = format!("{terminal}\n");
    let invalid_policy = format!("{}\n", policy.as_ref().unwrap());
    for (t, p) in [
        (Some(invalid_terminal.as_str()), policy.as_deref()),
        (Some(terminal.as_str()), Some(invalid_policy.as_str())),
        (None, policy.as_deref()),
        (Some("{}"), None),
    ] {
        assert!(store
            .complete_candidate_v2(&task, &node, &progress, &completed, &operation, 5, t, p)
            .await
            .is_err());
        assert_eq!(candidate_publication_bytes(&store, &task), original);
    }
    let (_, other_policy) = candidate_terminal_json(true);
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE tasks SET policy_trigger_json=?2 WHERE id=?1",
            rusqlite::params![task.as_str(), other_policy],
        )
        .unwrap();
    let before = candidate_publication_bytes(&store, &task);
    assert!(store
        .complete_candidate_v2(
            &task,
            &node,
            &progress,
            &completed,
            &operation,
            5,
            Some(&terminal),
            policy.as_deref()
        )
        .await
        .is_err());
    assert_eq!(candidate_publication_bytes(&store, &task), before);
}

#[tokio::test]
async fn candidate_structured_checked_read_refuses_corrupt_evidence() {
    for corruption in [
        "terminal_json='{}'",
        "policy_trigger_json='{}'",
        "terminal_json=NULL",
    ] {
        let (dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
        let completed = candidate_completed(&progress, false);
        let (terminal, policy) = candidate_terminal_json(true);
        let operation = OperationId::parse("structured-completion").unwrap();
        store
            .complete_candidate_v2(
                &task,
                &node,
                &progress,
                &completed,
                &operation,
                5,
                Some(&terminal),
                policy.as_deref(),
            )
            .await
            .unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                &format!("UPDATE task_node_checkpoints SET {corruption} WHERE task_id=?1"),
                [task.as_str()],
            )
            .unwrap();
        drop(store);
        let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
        let original = candidate_publication_bytes(&store, &task);
        assert!(
            store.candidate_progress_v1(&task, &node).await.is_err(),
            "{corruption}"
        );
        assert!(store
            .complete_candidate_v2(
                &task,
                &node,
                &progress,
                &completed,
                &operation,
                5,
                Some(&terminal),
                policy.as_deref()
            )
            .await
            .is_err());
        assert_eq!(candidate_publication_bytes(&store, &task), original);
    }
}

#[tokio::test]
async fn workflow_candidate_atomic_completion() {
    use bridge_core::task_store::{CandidateOutputV1, CandidatePublicationV1};
    let (dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
    let mut completed = progress.clone();
    completed.terminal = Some(CandidateOutputV1 {
        output: "quota".into(),
        ok: false,
        usage: Some(Default::default()),
    });
    store.conn.lock().unwrap().execute_batch("CREATE TRIGGER fail_completion BEFORE UPDATE ON task_candidate_progress_v1 BEGIN SELECT RAISE(ABORT,'publication fault'); END;").unwrap();
    let op = OperationId::parse("finish").unwrap();
    assert!(store
        .complete_candidate_v1(&task, &node, &progress, &completed, &op, 2)
        .await
        .is_err());
    drop(store);
    let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
    assert_eq!(
        store.candidate_progress_v1(&task, &node).await.unwrap(),
        Some(progress.clone())
    );
    assert!(store.node_checkpoints(&task).await.unwrap().is_empty());
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_completion")
        .unwrap();
    for expected in [
        CandidatePublicationV1::Applied,
        CandidatePublicationV1::Replayed,
    ] {
        assert_eq!(
            store
                .complete_candidate_v1(&task, &node, &progress, &completed, &op, 2)
                .await
                .unwrap(),
            expected
        );
    }
    drop(store);
    let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
    assert_eq!(
        store.candidate_progress_v1(&task, &node).await.unwrap(),
        Some(completed)
    );
    assert_eq!(store.node_checkpoints(&task).await.unwrap().len(), 1);
    assert!(store
        .node_terminal_evidence(&task)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn workflow_candidate_completion_reconciles_checkpoint() {
    use bridge_core::task_store::CandidateOutputV1;
    let (dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
    let mut terminal = progress.clone();
    terminal.terminal = Some(CandidateOutputV1 {
        output: "quota".into(),
        ok: false,
        usage: None,
    });
    store
        .put_candidate_progress_v1(&task, &node, Some(&progress), &terminal)
        .await
        .unwrap();
    drop(store);
    let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
    assert!(
        store.candidate_progress_v1(&task, &node).await.is_err(),
        "partial publication interrupts"
    );
    store
        .put_node_checkpoint(&task, &node, "quota", false, 2)
        .await
        .unwrap();
    drop(store);
    let mut store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
    assert_eq!(
        store.candidate_progress_v1(&task, &node).await.unwrap(),
        Some(terminal)
    );
    for column in ["output='conflict'", "ok=1", "usage_json='{}'"] {
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                &format!("UPDATE task_node_checkpoints SET {column} WHERE task_id=?1"),
                [task.as_str()],
            )
            .unwrap();
        drop(store);
        store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
        assert!(store.candidate_progress_v1(&task, &node).await.is_err());
        store.conn.lock().unwrap().execute(
                "UPDATE task_node_checkpoints SET output='quota',ok=0,usage_json=NULL WHERE task_id=?1", [task.as_str()],
            ).unwrap();
    }
    store.conn.lock().unwrap().execute(
            "UPDATE task_candidate_progress_v1 SET progress_json=?3 WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str(), serde_json::to_string(&progress).unwrap()],
        ).unwrap();
    drop(store);
    let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
    assert!(
        store.candidate_progress_v1(&task, &node).await.is_err(),
        "checkpoint-only publication interrupts"
    );
}

#[tokio::test]
async fn workflow_candidate_stale_resume_owner_cannot_prepare() {
    use bridge_core::task_store::{CandidatePhaseV1, TaskAttemptLocator};
    let (dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
    let original = store.get_attempt_locator(&task).await.unwrap().unwrap();
    let resumed = TaskAttemptLocator {
        identity: original.identity.resume().unwrap(),
        telemetry_unavailable: None,
    };
    store
        .claim_resume_attempt_with_locator(&task, 3, 2, &original, &resumed)
        .await
        .unwrap();
    drop(store);
    let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
    assert_eq!(
        store.candidate_progress_v1(&task, &node).await.unwrap(),
        Some(progress.clone())
    );
    let mut next = progress.clone();
    let mut successor = progress.visits[0].clone();
    successor.position = 1;
    successor.accounting_id = AttemptId::mint().unwrap().as_str().into();
    successor.cold_context = ContextId::parse("cold-b").unwrap();
    successor.phase = CandidatePhaseV1::Preparing;
    successor.rejection = None;
    next.visits.push(successor);
    assert!(store
        .put_candidate_progress_v1(&task, &node, Some(&progress), &next)
        .await
        .is_err());
    next.visits[1].owner = resumed.identity.clone();
    store
        .put_candidate_progress_v1(&task, &node, Some(&progress), &next)
        .await
        .unwrap();
    assert_eq!(next.visits[0].owner, original.identity);
    assert_eq!(next.visits[1].owner, resumed.identity);
    // A crash before accounting start is uncertainty, never preparation permission.
    drop(store);
    let store = SqliteStore::open(&dir.path().join("progress.db")).unwrap();
    assert!(store.candidate_progress_v1(&task, &node).await.is_err());
}

#[tokio::test]
async fn workflow_candidate_preparation_grant_is_exclusive() {
    use bridge_core::task_store::CandidatePublicationV1::{Applied, Replayed};
    let (_dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
    let preparations = std::sync::atomic::AtomicUsize::new(0);
    let prepare = |publication| {
        if publication == Applied {
            preparations.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    };
    let mut next = progress.clone();
    let mut successor = progress.visits[0].clone();
    successor.position = 1;
    successor.accounting_id = AttemptId::mint().unwrap().as_str().into();
    successor.cold_context = ContextId::parse("cold-b").unwrap();
    successor.phase = bridge_core::task_store::CandidatePhaseV1::Preparing;
    successor.rejection = None;
    next.visits.push(successor);
    let applied = store
        .put_candidate_progress_v1(&task, &node, Some(&progress), &next)
        .await
        .unwrap();
    assert_eq!(applied, Applied);
    prepare(applied);
    let mut competing = next.clone();
    competing.visits[1].accounting_id = AttemptId::mint().unwrap().as_str().into();
    competing.visits[1].cold_context = ContextId::parse("competing-b").unwrap();
    let proposal = store
        .put_candidate_progress_v1(&task, &node, Some(&progress), &competing)
        .await;
    if let Ok(publication) = proposal {
        prepare(publication);
    }
    assert!(
        proposal.is_err(),
        "the losing proposal grants no preparation"
    );
    for _ in 0..3 {
        let replayed = store
            .put_candidate_progress_v1(&task, &node, Some(&progress), &next)
            .await
            .unwrap();
        assert_eq!(replayed, Replayed);
        prepare(replayed);
    }
    assert_eq!(preparations.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn workflow_duplicate_preparation_publication_replays_without_second_preparation() {
    use bridge_core::task_store::{CandidatePhaseV1, CandidatePublicationV1};
    let (dir, store, task, node, progress) = candidate_prerequisite_fixture().await;
    let mut next = progress.clone();
    let mut visit = progress.visits[0].clone();
    visit.position = 1;
    visit.accounting_id = AttemptId::mint().unwrap().as_str().into();
    visit.cold_context = ContextId::parse("replay-preparation").unwrap();
    visit.phase = CandidatePhaseV1::Preparing;
    visit.rejection = None;
    next.visits.push(visit);
    let mut preparations = 0;
    for expected in [
        CandidatePublicationV1::Applied,
        CandidatePublicationV1::Replayed,
    ] {
        let publication = store
            .put_candidate_progress_v1(&task, &node, Some(&progress), &next)
            .await
            .unwrap();
        assert_eq!(publication, expected);
        if publication == CandidatePublicationV1::Applied {
            preparations += 1;
        }
    }
    assert_eq!(preparations, 1, "replay grants no second preparation");
    // Inspect raw stored bytes: an unprepared replay is deliberately not recoverable.
    drop(store);
    let conn = rusqlite::Connection::open(dir.path().join("progress.db")).unwrap();
    let stored: String = conn
        .query_row(
            "SELECT progress_json FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<bridge_core::task_store::CandidateProgressV1>(&stored).unwrap(),
        next
    );
}

#[tokio::test]
async fn workflow_resume_candidate_boundaries() {
    use bridge_core::execution_policy::BoundedReasonV1 as Reason;
    use bridge_core::fallback_runtime::{
        CandidateRecoveryV1 as Recovery, FrozenFallbackInvocationV1,
    };
    use bridge_core::routing::*;
    use bridge_core::task_store::{
        CandidateOutputV1 as Output, CandidatePhaseV1 as Phase, CandidateProgressV1,
        CandidateRejectionV1, CandidateVisitV1,
    };
    use std::collections::BTreeSet;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_str().unwrap().to_owned();
    let source = FallbackCandidateV1 {
        agent: AgentId::parse("a").unwrap(),
        model: "one".into(),
        posture: CandidatePostureV1 {
            cwd: cwd.clone(),
            session_cwd: cwd,
            ..Default::default()
        },
    };
    let mut target = source.clone();
    target.agent = AgentId::parse("b").unwrap();
    let chain = FrozenFallbackChainV1 {
        id: "chain".into(),
        source: source.clone(),
        causes: BTreeSet::from([FallbackCauseV1::QuotaExhausted]),
        steps: vec![target.clone()],
    };
    let frozen =
        || FrozenFallbackInvocationV1::freeze(vec![chain.clone()], source.clone()).unwrap();
    let no_admit = |_: &FallbackCandidateV1| panic!("no preparation or provider effects");
    let path = dir.path().join("p.db");
    let owner = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = TaskId::parse(owner.execution_id.as_str()).unwrap();
    let node = NodeId::parse("node").unwrap();
    let publish = async |store: &SqliteStore,
                         node: &NodeId,
                         expected: Option<&CandidateProgressV1>,
                         next: &CandidateProgressV1| {
        for visit in &next.visits {
            if store
                .with_usage_conn(|conn| {
                    conn.query_row(
                        "SELECT NOT EXISTS(SELECT 1 FROM usage_attempts_v1 WHERE id=?1)",
                        [&visit.accounting_id],
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(|_| BridgeError::StoreFailure)
                })
                .unwrap()
            {
                let candidate = if visit.position == 0 {
                    &next.source
                } else {
                    &next.chains[next.selected_chain.unwrap()].steps[visit.position - 1]
                };
                store
                    .start_usage_attempt_v1(&UsageAttemptV1 {
                        id: visit.accounting_id.clone(),
                        attribution: bridge_core::accounting::UsageAttributionV1 {
                            execution: Some(visit.owner.execution_id.as_str().into()),
                            run_attempt: Some(visit.owner.attempt_id.as_str().into()),
                            workflow: Some("code-review".into()),
                            node: Some(node.as_str().into()),
                            agent: candidate.agent.as_str().into(),
                            effective_model: Some(candidate.model.clone()),
                            effective_mode: candidate.posture.mode.clone(),
                            ..Default::default()
                        },
                        started_ms: 1,
                        utc_day: 0,
                        dispatched: false,
                        finalized: false,
                        usage: Default::default(),
                        cost_invalid: false,
                    })
                    .await
                    .unwrap();
            }
            store
                .update_usage_attempt_v1(
                    &visit.accounting_id,
                    visit.phase.dispatched(),
                    None,
                    false,
                )
                .await
                .unwrap();
        }
        store
            .put_candidate_progress_v1(&task, node, expected, next)
            .await
            .unwrap();
    };
    let read = async |store: &SqliteStore, node: &NodeId| {
        store
            .candidate_progress_v1(&task, node)
            .await
            .unwrap()
            .unwrap()
    };
    let store = SqliteStore::open(&path).unwrap();
    store
        .create_with_attempt_locator(
            &trec(task.as_str(), 1),
            &bridge_core::task_store::TaskAttemptLocator {
                identity: owner.clone(),
                telemetry_unavailable: None,
            },
        )
        .await
        .unwrap();
    // Recreate the immediately preceding schema, then reopen through migration.
    store
        .conn
        .lock()
        .unwrap()
        .execute("DROP TABLE task_candidate_progress_v1", [])
        .unwrap();
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    assert!(store
        .candidate_progress_v1(&task, &node)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM task_candidate_progress_v1", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    let mut p = frozen().progress();
    publish(&store, &node, None, &p).await;
    let visit = |position, owner| CandidateVisitV1 {
        position,
        owner,
        accounting_id: AttemptId::mint().unwrap().as_str().into(),
        cold_context: ContextId::parse(format!("cold-{position}")).unwrap(),
        phase: Phase::Preparing,
        rejection: None,
    };
    let mut next = p.clone();
    next.visits.push(visit(0, owner.clone()));
    publish(&store, &node, Some(&p), &next).await;
    p = next;
    for phase in [Phase::Prepared, Phase::PollFenced, Phase::Polled] {
        let mut next = p.clone();
        next.visits[0].phase = phase;
        publish(&store, &node, Some(&p), &next).await;
        p = next;
        assert_eq!(
            phase.dispatched(),
            phase == Phase::Polled,
            "pre-poll fences never claim dispatch"
        );
        assert!(
            frozen().restore(&p, |c| Ok(c.clone())).is_err(),
            "uncertain source interrupts"
        );
    }
    let mut next = p.clone();
    next.selected_chain = Some(0);
    next.visits[0].rejection = Some(CandidateRejectionV1 {
        diagnostic: candidate_diagnostic("quota.first", "First quota rejection"),
        non_acceptance: true,
        no_effects: true,
        cleanup_complete: true,
        persistence_error: None,
        canceled: false,
    });
    publish(&store, &node, Some(&p), &next).await;
    p = next;
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    assert_eq!(
        store.candidate_progress_v1(&task, &node).await.unwrap(),
        Some(p.clone())
    );
    for _ in 0..2 {
        assert_eq!(
            frozen().restore(&p, |c| Ok(c.clone())).unwrap().1,
            Recovery::Continue {
                candidate: Box::new(target.clone()),
                preceding_failure: Box::new(p.visits[0].rejection.clone().unwrap()),
            }
        );
    }
    let mut drift = p.clone();
    drift.chains[0].id = "drift".into();
    assert!(frozen().restore(&drift, |c| Ok(c.clone())).is_err());
    for missing in 0..5 {
        let mut unsafe_progress = p.clone();
        let rejection = unsafe_progress.visits[0].rejection.as_mut().unwrap();
        match missing {
            0 => rejection.non_acceptance = false,
            1 => rejection.no_effects = false,
            2 => rejection.cleanup_complete = false,
            3 => rejection.persistence_error = Some(Reason::parse("store failure").unwrap()),
            _ => rejection.canceled = true,
        }
        assert!(frozen()
            .restore(&unsafe_progress, |c| Ok(c.clone()))
            .is_err());
    }
    // Same-class diagnostics remain distinct across restart and terminal
    // failure, including B setup failures with a separate persistence error.
    let mut store = store;
    for (code, summary) in [
        ("quota.first", "First quota rejection"),
        ("quota.second", "Second quota rejection"),
    ] {
        for setup_failed in [false, true] {
            let failed_node =
                NodeId::parse(format!("{}-{setup_failed}", code.replace('.', "-"))).unwrap();
            let diagnostic = candidate_diagnostic(code, summary);
            let initial = frozen().progress();
            publish(&store, &failed_node, None, &initial).await;
            let mut previous = initial;
            let mut failure = p.clone();
            failure.visits[0].accounting_id = AttemptId::mint().unwrap().as_str().into();
            failure.visits[0].rejection.as_mut().unwrap().diagnostic = diagnostic.clone();
            for phase in [
                Phase::Preparing,
                Phase::Prepared,
                Phase::PollFenced,
                Phase::Polled,
            ] {
                let mut next = failure.clone();
                next.selected_chain = None;
                next.visits[0].phase = phase;
                next.visits[0].rejection = None;
                publish(&store, &failed_node, Some(&previous), &next).await;
                previous = next;
            }
            publish(&store, &failed_node, Some(&previous), &failure).await;
            drop(store);
            store = SqliteStore::open(&path).unwrap();
            failure = read(&store, &failed_node).await;
            assert_eq!(failure.primary_failure().unwrap().diagnostic, diagnostic);
            assert_eq!(
                frozen().restore(&failure, |c| Ok(c.clone())).unwrap().1,
                Recovery::Continue {
                    candidate: Box::new(target.clone()),
                    preceding_failure: Box::new(failure.visits[0].rejection.clone().unwrap())
                }
            );
            if setup_failed {
                for phase in [Phase::Preparing, Phase::Prepared] {
                    let mut next = failure.clone();
                    if next.visits.len() == 1 {
                        next.visits.push(visit(1, owner.clone()));
                    }
                    next.visits[1].phase = phase;
                    publish(&store, &failed_node, Some(&failure), &next).await;
                    failure = next;
                }
                let mut next = failure.clone();
                let mut setup = next.visits[0].rejection.clone().unwrap();
                setup.diagnostic = candidate_diagnostic("setup.failed", "B preparation failed");
                setup.persistence_error = Some(Reason::parse("store failure").unwrap());
                next.visits[1].rejection = Some(setup);
                publish(&store, &failed_node, Some(&failure), &next).await;
                failure = next;
                assert!(!failure.visits[1].phase.dispatched());
            } else {
                assert!(frozen()
                    .restore(&failure, |_| Err(BridgeError::InvalidStateTransition))
                    .is_err());
            }
            let rejected = failure.clone();
            failure.terminal = Some(Output {
                output: summary.into(),
                ok: false,
                usage: None,
            });
            publish(&store, &failed_node, Some(&rejected), &failure).await;
            store
                .put_node_checkpoint(&task, &failed_node, summary, false, 3)
                .await
                .unwrap();
            drop(store);
            store = SqliteStore::open(&path).unwrap();
            let completed = read(&store, &failed_node).await;
            assert_eq!(completed, failure);
            assert_eq!(completed.primary_failure().unwrap().diagnostic, diagnostic);
            assert_eq!(
                frozen().restore(&completed, no_admit).unwrap().1,
                Recovery::Completed(completed.terminal.clone().unwrap())
            );
            publish(&store, &failed_node, None, &completed).await;
            let mut rewritten = completed.clone();
            rewritten.terminal.as_mut().unwrap().output = "changed failure".into();
            assert!(store
                .put_candidate_progress_v1(&task, &failed_node, Some(&completed), &rewritten)
                .await
                .is_err());
        }
    }
    let settled = p.clone();
    let mut next = p.clone();
    next.visits.push(visit(1, owner.clone()));
    publish(&store, &node, Some(&p), &next).await;
    p = next;
    publish(&store, &node, Some(&settled), &p).await; // exact duplicate
    assert!(store
        .put_candidate_progress_v1(&task, &node, Some(&settled), &settled)
        .await
        .is_err());
    drop(store);
    for phase in [
        Phase::Preparing,
        Phase::Prepared,
        Phase::PollFenced,
        Phase::Polled,
    ] {
        let store = SqliteStore::open(&path).unwrap();
        let durable = read(&store, &node).await;
        let mut next = durable.clone();
        next.visits[1].phase = phase;
        publish(&store, &node, Some(&durable), &next).await;
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        p = read(&store, &node).await;
        for _ in 0..2 {
            assert!(frozen().restore(&p, no_admit).is_err());
        }
    }
    let store = SqliteStore::open(&path).unwrap();
    let mut next = p.clone();
    next.terminal = Some(Output {
        output: "B answer".into(),
        ok: true,
        usage: None,
    });
    publish(&store, &node, Some(&p), &next).await;
    p = next;
    store
        .put_node_checkpoint(&task, &node, "B answer", true, 3)
        .await
        .unwrap();
    drop(store);
    let store = SqliteStore::open(&path).unwrap();
    let completed = read(&store, &node).await;
    for _ in 0..2 {
        assert_eq!(
            frozen().restore(&completed, no_admit).unwrap().1,
            Recovery::Completed(completed.terminal.clone().unwrap())
        );
        publish(&store, &node, None, &completed).await;
    }
    let mut conflict = completed.clone();
    conflict.terminal.as_mut().unwrap().output = "changed".into();
    assert!(store
        .put_candidate_progress_v1(&task, &node, Some(&completed), &conflict)
        .await
        .is_err());
    assert_eq!(
        store.node_checkpoints(&task).await.unwrap()[0].1,
        "B answer"
    );
    assert_eq!(completed.visits.len(), 2);
    assert_eq!(completed.visits[0].owner, owner);
    assert_eq!(completed, p);
}

#[tokio::test]
async fn w3b_schema_and_checkpoints() {
    let s = SqliteStore::open_in_memory().unwrap();
    let t = TaskId::parse("t").unwrap();
    s.create(&TaskRecord {
        id: t.clone(),
        workflow: "wf".into(),
        status: TaskRecordStatus::Working,
        result: None,
        error: None,
        created_ms: 1,
        updated_ms: 1,
        last_artifact_ms: None,
        input: "DIFF".into(),
        workflow_spec_json: Some("{\"v\":1}".into()),
        resume_attempts: 0,
        session_cwd: None,
        batch_id: None,
        item_id: None,
        artifacts_purged_at: None,
    })
    .await
    .unwrap();
    use bridge_core::ids::NodeId;
    use bridge_core::task_store::ResumeClaim;
    s.put_node_checkpoint(&t, &NodeId::parse("codex").unwrap(), "OUT", true, 2)
        .await
        .unwrap();
    assert_eq!(s.node_checkpoints(&t).await.unwrap()[0].1, "OUT");
    assert!(matches!(
        s.claim_resume_attempt(&t, 1, 9).await.unwrap(),
        ResumeClaim::Resumable { attempt: 1 }
    ));
    assert!(matches!(
        s.claim_resume_attempt(&t, 1, 9).await.unwrap(),
        ResumeClaim::Exhausted
    ));
    assert_eq!(s.working_tasks().await.unwrap()[0].input, "DIFF");
}

#[tokio::test]
async fn node_checkpoint_roundtrips_usage_and_old_rows_read_none() {
    let store = SqliteStore::open_in_memory().unwrap();
    let task = TaskId::parse("t-usage").unwrap();
    let op = OperationId::parse("op-t-usage").unwrap();
    store.create(&trec("t-usage", 1)).await.unwrap();
    let node = NodeId::parse("member").unwrap();
    let usage = bridge_core::orch::UsageSnapshot {
        used: Some(15071),
        size: Some(258400),
        cost: None,
        terminal: None,
        at_ms: 7,
    };
    store
        .put_node_checkpoint_sequenced(&task, &node, &op, "OUT", true, 7, Some(&usage))
        .await
        .unwrap();

    let cps = store.node_checkpoints(&task).await.unwrap();
    assert_eq!(cps.len(), 1);
    let (n, out, ok, got) = &cps[0];
    assert_eq!(n.as_str(), "member");
    assert_eq!(out, "OUT");
    assert!(ok);
    assert_eq!(got.as_ref().unwrap().used, Some(15071));

    let evs = store.journal_from(&task, -1).await.unwrap();
    assert!(matches!(
        &evs[0].kind,
        bridge_core::orch::OrchEventKind::NodeFinished { usage: Some(got), .. } if got == &usage
    ));

    let node2 = NodeId::parse("legacy").unwrap();
    store
        .put_node_checkpoint_sequenced(&task, &node2, &op, "L", true, 8, None)
        .await
        .unwrap();
    let cps = store.node_checkpoints(&task).await.unwrap();
    let legacy = cps
        .iter()
        .find(|(node, ..)| node.as_str() == "legacy")
        .unwrap();
    assert!(legacy.3.is_none(), "absent usage reads back as None");
}

#[tokio::test]
async fn session_cwd_sqlite_roundtrip() {
    // A TaskRecord with session_cwd=Some("/req") must survive create→get via SQLite.
    let s = SqliteStore::open_in_memory().unwrap();
    let id = TaskId::parse("cwd-sq-1").unwrap();
    s.create(&TaskRecord {
        id: id.clone(),
        workflow: "code-review".into(),
        status: TaskRecordStatus::Working,
        result: None,
        error: None,
        created_ms: 1,
        updated_ms: 1,
        last_artifact_ms: None,
        input: "DIFF".into(),
        workflow_spec_json: None,
        resume_attempts: 0,
        session_cwd: Some("/req".to_string()),
        batch_id: None,
        item_id: None,
        artifacts_purged_at: None,
    })
    .await
    .unwrap();
    let got = s.get(&id).await.unwrap().unwrap();
    assert_eq!(
        got.session_cwd.as_deref(),
        Some("/req"),
        "session_cwd must survive SQLite create→get"
    );
}

#[tokio::test]
async fn migration_on_old_schema_db_with_cascade_and_fk() {
    // Old DB with only the ORIGINAL tasks table; insert a row; reopen TWICE with new code →
    // columns added (idempotent), row intact, foreign_keys ON, ON DELETE CASCADE works.
    let dir = std::env::temp_dir().join(format!("a2a-w3b-mig-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("m.db");
    {
        use rusqlite::Connection;
        let c = Connection::open(&path).unwrap();
        // Pre-create the legacy 5-column task_node_checkpoints table (no `seq` column) and
        // insert one row — exercises the ALTER-add-seq-on-a-populated-table path.
        c.execute_batch(
            "CREATE TABLE tasks(id TEXT PRIMARY KEY, workflow TEXT NOT NULL, \
                 status TEXT NOT NULL, result TEXT, error TEXT, \
                 created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);
                 CREATE TABLE task_node_checkpoints(
                     task_id TEXT NOT NULL, node_id TEXT NOT NULL,
                     output TEXT NOT NULL, ok INTEGER NOT NULL, ts INTEGER NOT NULL,
                     PRIMARY KEY(task_id, node_id),
                     FOREIGN KEY(task_id) REFERENCES tasks(id) ON DELETE CASCADE
                 );",
        )
        .unwrap();
        c.execute(
                "INSERT INTO tasks(id,workflow,status,created_ms,updated_ms) VALUES('old','wf','working',1,1)",
                [],
            )
            .unwrap();
        // Insert a legacy checkpoint row (no seq column).
        c.execute(
                "INSERT INTO task_node_checkpoints(task_id,node_id,output,ok,ts) VALUES('old','n','o',1,2)",
                [],
            )
            .unwrap();
    }
    // First reopen: migrates — adds tasks columns (last_event_seq, terminal_seq, etc.),
    // adds seq to task_node_checkpoints, creates task_node_starts.
    {
        let s = SqliteStore::open(&path).unwrap();
        let got = s
            .get(&TaskId::parse("old").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.status, TaskRecordStatus::Working);
        assert_eq!(got.input, ""); // default for migrated row
        assert_eq!(got.session_cwd, None); // NULL for migrated old row
        use bridge_core::ids::NodeId;
        let old = TaskId::parse("old").unwrap();
        // Verify the migration added the new columns by checking PRAGMA.
        {
            let conn = s.conn.lock().unwrap();
            let mut stmt = conn.prepare("PRAGMA table_info(tasks)").unwrap();
            let cols: HashSet<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(
                cols.contains("last_event_seq"),
                "tasks.last_event_seq must exist after migration"
            );
            assert!(
                cols.contains("terminal_seq"),
                "tasks.terminal_seq must exist after migration"
            );
            let mut stmt2 = conn
                .prepare("PRAGMA table_info(task_node_checkpoints)")
                .unwrap();
            let cp_cols: HashSet<String> = stmt2
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(
                cp_cols.contains("seq"),
                "task_node_checkpoints.seq must exist after migration"
            );
            assert!(
                cp_cols.contains("usage_json"),
                "task_node_checkpoints.usage_json must exist after migration"
            );
            assert!(
                cp_cols.contains("terminal_json"),
                "task_node_checkpoints.terminal_json must exist after migration"
            );
            assert!(
                cp_cols.contains("policy_trigger_json"),
                "task_node_checkpoints.policy_trigger_json must exist after migration"
            );
            // task_node_starts must exist.
            let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='task_node_starts'",
                    [],
                    |row| row.get(0),
                ).unwrap();
            assert_eq!(count, 1, "task_node_starts table must be created");
        }
        // The pre-existing legacy checkpoint row should appear as seq=0 in the snapshot.
        let snap = s.progress_snapshot(&old).await.unwrap();
        let legacy_cp = snap.checkpoints.iter().find(|c| c.0.as_str() == "n");
        assert!(
            legacy_cp.is_some(),
            "legacy checkpoint must appear in snapshot"
        );
        assert_eq!(legacy_cp.unwrap().3, 0, "legacy NULL seq must map to 0");
        let cps = s.node_checkpoints(&old).await.unwrap();
        let legacy = cps.iter().find(|(node, ..)| node.as_str() == "n").unwrap();
        assert!(legacy.3.is_none(), "legacy NULL usage_json maps to None");
        // A seq write on the freshly-migrated task works from the DEFAULT 0 baseline.
        let op = OperationId::parse("op-old").unwrap();
        let first = s
            .record_node_started(&old, &NodeId::parse("m").unwrap(), &op, 10)
            .await
            .unwrap();
        assert_eq!(
            first, 1,
            "first seq on a migrated task (last_event_seq DEFAULT 0) must be 1"
        );
        // Adding a new checkpoint still works.
        s.node_checkpoints(&old).await.unwrap(); // already 1
                                                 // Verify we can't double-insert the legacy checkpoint (write-once).
        let res = s
            .put_node_checkpoint(&old, &NodeId::parse("n").unwrap(), "o2", true, 3)
            .await;
        assert!(
            res.is_err(),
            "write-once must be enforced for the legacy checkpoint key"
        );
    }
    // Second reopen: migration idempotent (no duplicate-column error), foreign_keys ON, cascade.
    {
        let s = SqliteStore::open(&path).unwrap();
        assert!(s.foreign_keys_on().unwrap()); // test helper
        let old = TaskId::parse("old").unwrap();
        // delete the parent task → checkpoint cascades away
        s.delete_for_test(&old).unwrap(); // test helper: DELETE FROM tasks WHERE id=?
        assert_eq!(s.node_checkpoints(&old).await.unwrap().len(), 0);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn migration_adds_journal_table_and_birth_flag() {
    let store = SqliteStore::open_in_memory().unwrap();
    let conn = store.conn.lock().unwrap();
    let tbl: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='task_journal'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tbl, 1);
    let col: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('tasks') WHERE name='journal_complete_from_birth'",
                [],
                |r| r.get(0),
            )
            .unwrap();
    assert_eq!(col, 1);
}

#[tokio::test]
async fn sqlite_seq_and_snapshot() {
    let s = SqliteStore::open_in_memory().unwrap();
    use bridge_core::ids::NodeId;
    let t = TaskId::parse("t").unwrap();
    s.create(&trec("t", 1)).await.unwrap();
    let op = OperationId::parse("op-t").unwrap();
    let s1 = s
        .record_node_started(&t, &NodeId::parse("a").unwrap(), &op, 1)
        .await
        .unwrap();
    let s2 = s
        .put_node_checkpoint_sequenced(&t, &NodeId::parse("a").unwrap(), &op, "OUT", true, 2, None)
        .await
        .unwrap();
    assert!(s2 > s1);
    let snap = s.progress_snapshot(&t).await.unwrap();
    assert_eq!(snap.checkpoints[0].3, s2); // seq carried
    assert!(snap.starts.is_empty()); // start cleared on finish
                                     // record_node_started is an UPSERT (resume re-emit): no PK error
    let r1 = s
        .record_node_started(&t, &NodeId::parse("b").unwrap(), &op, 3)
        .await
        .unwrap();
    let r2 = s
        .record_node_started(&t, &NodeId::parse("b").unwrap(), &op, 4)
        .await
        .unwrap();
    assert!(r2 > r1);
    let term = s
        .set_terminal_sequenced(&t, &op, TaskRecordStatus::Completed, Some("R"), None, 5)
        .await
        .unwrap();
    assert_eq!(
        s.progress_snapshot(&t).await.unwrap().terminal_seq,
        Some(term)
    );
}

#[tokio::test]
async fn sqlite_v2_checkpoint_replay_is_exact_and_trigger_commit_is_atomic() {
    let clock = Arc::new(AtomicI64::new(100));
    let store = SqliteStore::open_in_memory_with_clock({
        let clock = Arc::clone(&clock);
        Arc::new(move || clock.load(Ordering::SeqCst))
    })
    .unwrap();
    let task = TaskId::parse("sqlite-v2-checkpoint").unwrap();
    let operation = OperationId::parse("op-sqlite-v2-checkpoint").unwrap();
    let selected = NodeId::parse("selected").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();

    let attempt = AttemptId::parse("attempt-22222222222222222222222222222222").unwrap();
    let trigger = PolicyTriggerV1 {
        schema_version: 1,
        id: ControlEventIdV1::for_attempt(&attempt, 0),
        node: PolicyNodeRefV1::from_node_id(0, selected.as_str()),
        policy: FanOutPolicyNameV1::FailFast,
        grace_ms: None,
    };
    let trigger_json = String::from_utf8(trigger.encode_canonical().unwrap()).unwrap();
    let terminal = NodeTerminalV1 {
        schema_version: 1,
        primary: NodePrimaryDispositionV1::Failed,
        cleanup: NodeCleanupV1 {
            disposition: NodeCleanupDispositionV1::Complete,
            duration_ms: 3,
        },
        cause: None,
        prompt_may_have_been_accepted: false,
        degraded_ancestry: false,
        policy_trigger_id: Some(trigger.id.clone()),
    };
    let terminal_json = String::from_utf8(terminal.encode_canonical().unwrap()).unwrap();
    let usage = UsageSnapshot {
        used: Some(7),
        size: Some(11),
        cost: None,
        terminal: None,
        at_ms: 5,
    };

    let start_seq = store
        .record_node_started(&task, &selected, &operation, 4)
        .await
        .unwrap();
    let checkpoint_seq = store
        .put_node_checkpoint_sequenced_v2(
            &task,
            &selected,
            &operation,
            "FAILED",
            false,
            5,
            Some(&usage),
            &terminal_json,
            Some(&trigger_json),
        )
        .await
        .unwrap();
    assert!(checkpoint_seq > start_seq);
    assert_eq!(
        store
            .put_node_checkpoint_sequenced_v2(
                &task,
                &selected,
                &operation,
                "FAILED",
                false,
                999,
                Some(&usage),
                &terminal_json,
                Some(&trigger_json),
            )
            .await
            .unwrap(),
        checkpoint_seq
    );
    assert!(
        store
            .put_node_checkpoint_sequenced_v2(
                &task,
                &selected,
                &operation,
                "FAILED",
                false,
                999,
                Some(&usage),
                &terminal_json,
                None,
            )
            .await
            .is_err(),
        "dropping a selected checkpoint's trigger is a conflicting replay"
    );

    let independent = NodeId::parse("independent").unwrap();
    let independent_terminal = NodeTerminalV1 {
        policy_trigger_id: None,
        primary: NodePrimaryDispositionV1::Completed,
        ..terminal.clone()
    };
    let independent_terminal_json =
        String::from_utf8(independent_terminal.encode_canonical().unwrap()).unwrap();
    clock.store(150, Ordering::SeqCst);
    let independent_seq = store
        .put_node_checkpoint_sequenced_v2(
            &task,
            &independent,
            &operation,
            "OK",
            true,
            6,
            None,
            &independent_terminal_json,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .put_node_checkpoint_sequenced_v2(
                &task,
                &independent,
                &operation,
                "OK",
                true,
                777,
                None,
                &independent_terminal_json,
                None,
            )
            .await
            .unwrap(),
        independent_seq,
        "task-level policy evidence must not contaminate a trigger-less checkpoint replay"
    );

    let conflicting_trigger = PolicyTriggerV1 {
        schema_version: 1,
        id: ControlEventIdV1::for_attempt(&attempt, 1),
        node: PolicyNodeRefV1::from_node_id(2, "conflict"),
        policy: FanOutPolicyNameV1::FailFast,
        grace_ms: None,
    };
    let conflicting_trigger_json =
        String::from_utf8(conflicting_trigger.encode_canonical().unwrap()).unwrap();
    let conflicting_terminal = NodeTerminalV1 {
        policy_trigger_id: Some(conflicting_trigger.id.clone()),
        ..terminal.clone()
    };
    let conflicting_terminal_json =
        String::from_utf8(conflicting_terminal.encode_canonical().unwrap()).unwrap();
    clock.store(200, Ordering::SeqCst);
    assert!(store
        .put_node_checkpoint_sequenced_v2(
            &task,
            &NodeId::parse("conflict").unwrap(),
            &operation,
            "FAILED",
            false,
            7,
            None,
            &conflicting_terminal_json,
            Some(&conflicting_trigger_json),
        )
        .await
        .is_err());
    assert_eq!(
        store.get(&task).await.unwrap().unwrap().last_artifact_ms,
        Some(150),
        "the rejected SQLite transaction must roll back recency"
    );

    let checkpoint_state: (i64, i64, i64) = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*),
                        SUM(CASE WHEN policy_trigger_json IS NOT NULL THEN 1 ELSE 0 END),
                        (SELECT COUNT(*) FROM task_node_starts WHERE task_id=?1)
                 FROM task_node_checkpoints WHERE task_id=?1",
            rusqlite::params![task.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(checkpoint_state, (2, 1, 0));
    assert_eq!(store.node_terminal_evidence(&task).await.unwrap().len(), 2);
    assert_eq!(
        store
            .workflow_task_evidence(&task)
            .await
            .unwrap()
            .policy_trigger_json
            .as_deref(),
        Some(trigger_json.as_str())
    );
    let events = store.journal_from(&task, -1).await.unwrap();
    assert_eq!(
        events.len(),
        3,
        "one start and two unique finishes are durable"
    );
    assert!(matches!(
        &events[1].kind,
        bridge_core::orch::OrchEventKind::NodeFinished {
            terminal_json: Some(stored_terminal),
            policy_trigger_json: Some(stored_trigger),
            ..
        } if stored_terminal == &terminal_json && stored_trigger == &trigger_json
    ));
}

#[tokio::test]
async fn sqlite_pending_terminal_outcome_stays_hidden_until_projection_is_ready() {
    let store = SqliteStore::open_in_memory().unwrap();
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
    store
        .create_with_attempt_locator(
            &trec(task.as_str(), 1),
            &bridge_core::task_store::TaskAttemptLocator {
                identity: identity.clone(),
                telemetry_unavailable: None,
            },
        )
        .await
        .unwrap();
    let terminal = bridge_core::workflow_history::AttemptTerminal {
        completed_ms: 2,
        work_ms: 1,
        end_to_end_ms: 1,
        queue_ms: 0,
        cancellation_ms: 0,
        cleanup_ms: 0,
        finalization_ms: 0,
        outcome: "completed_degraded".into(),
        terminal_reason: "owner_finalized".into(),
        producer_terminal: "unknown".into(),
        final_message: "unknown".into(),
        process_liveness: "unknown".into(),
        terminal_evidence_capability: "not_applicable".into(),
        terminal_evidence_version: "none".into(),
        terminal_evidence_source: "none".into(),
        terminal_evidence_complete: true,
        terminal_evidence_counts: Default::default(),
        degraded: true,
        prompt_acceptance: "not_dispatched".into(),
        cleanup_disposition: "complete".into(),
        node_counts: Default::default(),
        policy_trigger_json: None,
        phase_durations: Vec::new(),
        telemetry_complete: true,
        monotonic_clock: true,
    };
    store
        .set_terminal_sequenced_pending(
            &task,
            &OperationId::parse(format!("op-{}", task.as_str())).unwrap(),
            TaskRecordStatus::Completed,
            Some(""),
            None,
            2,
            &identity.attempt_id,
            &terminal,
        )
        .await
        .unwrap();

    assert_eq!(
        store.get(&task).await.unwrap().unwrap().status,
        TaskRecordStatus::Working
    );
    assert_eq!(
        store
            .workflow_task_evidence(&task)
            .await
            .unwrap()
            .workflow_outcome,
        None
    );

    store
        .mark_terminal_projection_ready(&task, &identity.attempt_id)
        .await
        .unwrap();
    assert_eq!(
        store
            .workflow_task_evidence(&task)
            .await
            .unwrap()
            .workflow_outcome,
        Some(bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded)
    );
}

async fn recovery_fence_contract(store: impl bridge_core::task_store::TaskStore) {
    use bridge_core::task_store::TaskAttemptLocator;
    let op = bridge_core::ids::OperationId::parse("op-recovery").unwrap();
    let mut accepted = Vec::new();
    for scenario in [
        "claim",
        "refusal",
        "duplicate",
        "live claim",
        "live refusal",
    ] {
        let first = TaskAttemptLocator {
            identity: bridge_core::ids::AttemptIdentity::initial().unwrap(),
            telemetry_unavailable: None,
        };
        let observed = trec(first.identity.execution_id.as_str(), 1);
        let task = &observed.id;
        store.create(&observed).await.unwrap();
        store.put_attempt_locator(task, &first).await.unwrap();
        let next = TaskAttemptLocator {
            identity: first.identity.resume().unwrap(),
            telemetry_unavailable: None,
        };
        if scenario == "duplicate" {
            store
                .set_recovery_terminal(
                    &observed,
                    &op,
                    TaskRecordStatus::Completed,
                    Some("done"),
                    None,
                    2,
                )
                .await
                .unwrap();
        } else if scenario.starts_with("live") {
            store
                .claim_recovery_attempt(&observed, 3, 2, &first, &next)
                .await
                .unwrap();
        } else {
            store
                .claim_resume_attempt_with_locator(task, 3, 2, &first, &next)
                .await
                .unwrap();
        }
        let before = store.get(task).await.unwrap();
        let journal = serde_json::to_value(store.journal_from(task, -1).await.unwrap()).unwrap();
        let observed = if scenario.starts_with("live") {
            before.clone().unwrap()
        } else {
            observed.clone()
        };
        let changed = match scenario {
            "claim" | "live claim" => {
                let late = TaskAttemptLocator {
                    identity: next.identity.resume().unwrap(),
                    telemetry_unavailable: None,
                };
                store
                    .claim_recovery_attempt(&observed, 3, 3, &next, &late)
                    .await
                    .is_ok()
            }
            "refusal" | "live refusal" => store
                .set_recovery_terminal(
                    &observed,
                    &op,
                    TaskRecordStatus::Interrupted,
                    None,
                    Some("stale"),
                    3,
                )
                .await
                .is_ok(),
            _ => store
                .set_recovery_terminal(
                    &observed,
                    &op,
                    TaskRecordStatus::Completed,
                    Some("done"),
                    None,
                    3,
                )
                .await
                .is_ok(),
        };
        if changed {
            accepted.push(scenario);
            continue;
        }
        assert_eq!(before, store.get(task).await.unwrap());
        assert_eq!(
            journal,
            serde_json::to_value(store.journal_from(task, -1).await.unwrap()).unwrap()
        );
        assert_eq!(
            store.get_attempt_locator(task).await.unwrap().unwrap(),
            if scenario == "duplicate" { first } else { next }
        );
    }
    assert!(accepted.is_empty(), "accepted stale writes: {accepted:?}");
}

#[tokio::test]
async fn issue261_memory() {
    recovery_fence_contract(bridge_core::task_store::MemoryTaskStore::new()).await;
}
#[tokio::test]
async fn issue261_sqlite() {
    recovery_fence_contract(SqliteStore::open_in_memory().unwrap()).await;
}

async fn journal_write_matches_typed<S: bridge_core::task_store::TaskStore>(store: S) {
    use bridge_core::ids::{NodeId, OperationId};
    use bridge_core::orch::OrchEventKind;
    let t = TaskId::parse("task-j").unwrap();
    store.create(&trec("task-j", 1)).await.unwrap();
    let a = NodeId::parse("a").unwrap();
    let op = OperationId::parse("op-task-j").unwrap();
    let usage = bridge_core::orch::UsageSnapshot {
        used: Some(15071),
        size: Some(258400),
        cost: None,
        terminal: None,
        at_ms: 7,
    };
    let s1 = store.record_node_started(&t, &a, &op, 1).await.unwrap();
    let s2 = store
        .put_node_checkpoint_sequenced(&t, &a, &op, "oA", true, 2, Some(&usage))
        .await
        .unwrap();
    let evs = store.journal_from(&t, -1).await.unwrap();
    assert_eq!(evs.len(), 2);
    assert!(matches!(evs[0].kind, OrchEventKind::NodeStarted { .. }) && evs[0].seq == s1);
    assert!(
        matches!(&evs[1].kind, OrchEventKind::NodeFinished { output, usage: Some(got), .. } if output == "oA" && got == &usage)
            && evs[1].seq == s2
    );
    assert_eq!(evs[0].operation_id.as_str(), "op-task-j");
}

#[tokio::test]
async fn node_selection_journal_roundtrip_is_backward_compatible() {
    use bridge_core::domain::{EffectiveConfig, Effort};
    use bridge_core::orch::OrchEventKind;
    use bridge_core::task_store::TaskStore;
    for store in [
        Box::new(SqliteStore::open_in_memory().unwrap()) as Box<dyn TaskStore>,
        Box::new(bridge_core::task_store::MemoryTaskStore::new()),
    ] {
        let task = TaskId::parse("selection-journal").unwrap();
        store.create(&trec(task.as_str(), 1)).await.unwrap();
        let op = OperationId::parse("selection-op").unwrap();
        for (id, model) in [
            ("a", "opencode-go/kimi-k3"),
            ("b", "opencode-go/deepseek-v4-pro"),
        ] {
            let selection = EffectiveConfig {
                model: Some(model.into()),
                effort: Some(Effort::High),
                mode: Some("code".into()),
            };
            store
                .record_node_started_with_selection(
                    &task,
                    &NodeId::parse(id).unwrap(),
                    &op,
                    1,
                    Some(&selection),
                )
                .await
                .unwrap();
        }
        let journal = store.journal_from(&task, -1).await.unwrap();
        assert_eq!(journal.len(), 2);
        for (event, model) in journal
            .iter()
            .zip(["opencode-go/kimi-k3", "opencode-go/deepseek-v4-pro"])
        {
            let encoded = serde_json::to_string(event).unwrap();
            let decoded: bridge_core::orch::OrchEvent = serde_json::from_str(&encoded).unwrap();
            assert!(
                matches!(decoded.kind, OrchEventKind::NodeStarted { selection: Some(ref s), .. } if s.model.as_deref() == Some(model))
            );
        }
    }
    let old: OrchEventKind = serde_json::from_str(r#"{"kind":"node_started","node":"a"}"#).unwrap();
    assert!(matches!(
        old,
        OrchEventKind::NodeStarted {
            selection: None,
            ..
        }
    ));
}

#[tokio::test]
async fn sqlite_journal_write() {
    journal_write_matches_typed(SqliteStore::open_in_memory().unwrap()).await;
}

#[tokio::test]
async fn memory_journal_write() {
    journal_write_matches_typed(bridge_core::task_store::MemoryTaskStore::new()).await;
}

async fn rich_event_journals<S: bridge_core::task_store::TaskStore>(store: S) {
    use bridge_core::orch::OrchEventKind;

    let t = TaskId::parse("task-r").unwrap();
    store.create(&trec("task-r", 1)).await.unwrap();
    let op = OperationId::parse("op-task-r").unwrap();
    let seq = store
        .record_event_sequenced(&t, &op, 7, OrchEventKind::Plan { entries: vec![] })
        .await
        .unwrap();
    let evs = store.journal_from(&t, -1).await.unwrap();
    assert_eq!(evs.len(), 1);
    assert!(
        matches!(evs[0].kind, OrchEventKind::Plan { .. })
            && evs[0].seq == seq
            && evs[0].operation_id.as_str() == "op-task-r"
    );
    let snap = store.progress_snapshot(&t).await.unwrap();
    assert!(snap.checkpoints.is_empty() && snap.starts.is_empty());
}

#[tokio::test]
async fn sqlite_rich_event() {
    rich_event_journals(SqliteStore::open_in_memory().unwrap()).await;
}

#[tokio::test]
async fn memory_rich_event() {
    rich_event_journals(bridge_core::task_store::MemoryTaskStore::new()).await;
}

async fn diagnostic_event_journals<S: bridge_core::task_store::TaskStore>(store: S) {
    use bridge_core::diagnostics::{
        DiagnosticEvent, DiagnosticPhase, DiagnosticRedactor, PersistedPhaseTransition,
        PersistedPhaseTransitionInput, PhaseStatus,
    };
    use bridge_core::orch::OrchEventKind;

    let task = TaskId::parse("task-diagnostic").unwrap();
    let operation = OperationId::parse("op-task-diagnostic").unwrap();
    store.create(&trec("task-diagnostic", 1)).await.unwrap();
    let diagnostic = DiagnosticEvent::new(
        PersistedPhaseTransition::build(
            PersistedPhaseTransitionInput {
                phase: DiagnosticPhase::Initialize,
                status: PhaseStatus::Started,
                at_ms: 7,
                operation: None,
                code: Some("acp.initialize.started".into()),
                auth: None,
            },
            &DiagnosticRedactor::default(),
        )
        .unwrap(),
        None,
    )
    .unwrap();
    let seq = store
        .record_event_sequenced(
            &task,
            &operation,
            7,
            OrchEventKind::Progress {
                progress: bridge_core::orch::ProgressPayload::diagnostic(diagnostic),
            },
        )
        .await
        .unwrap();

    let events = store.journal_from(&task, -1).await.unwrap();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0].kind,
        OrchEventKind::Progress { progress }
            if progress.text() == "diagnostic transition"
                && progress.diagnostic_event().is_some()
    ));
    assert_eq!(events[0].seq, seq);
    let snapshot = store.progress_snapshot(&task).await.unwrap();
    assert!(snapshot.checkpoints.is_empty() && snapshot.starts.is_empty());
}

#[tokio::test]
async fn sqlite_diagnostic_event() {
    diagnostic_event_journals(SqliteStore::open_in_memory().unwrap()).await;
}

#[tokio::test]
async fn memory_diagnostic_event() {
    diagnostic_event_journals(bridge_core::task_store::MemoryTaskStore::new()).await;
}

#[tokio::test]
async fn sqlite_journal_jsonl_bounded_body_and_counts() {
    let store = SqliteStore::open_in_memory().unwrap();
    let task = TaskId::parse("task-journal").unwrap();
    let op = OperationId::parse("op-journal").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();

    store
        .record_event_sequenced(
            &task,
            &op,
            10,
            bridge_core::orch::OrchEventKind::Progress {
                progress: bridge_core::orch::ProgressPayload::legacy("one"),
            },
        )
        .await
        .unwrap();
    store
        .record_event_sequenced(
            &task,
            &op,
            11,
            bridge_core::orch::OrchEventKind::Progress {
                progress: bridge_core::orch::ProgressPayload::legacy("two"),
            },
        )
        .await
        .unwrap();

    let read = store
        .journal_jsonl_bounded(&task, 10, 10_000)
        .await
        .unwrap();

    match read {
        bridge_core::task_store::JournalRead::Body {
            jsonl,
            events,
            bytes,
        } => {
            assert_eq!(events, 2);
            assert_eq!(bytes as usize, jsonl.len());
            assert!(jsonl.ends_with('\n'));
            let parsed = jsonl
                .lines()
                .map(|line| serde_json::from_str::<bridge_core::orch::OrchEvent>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(parsed.len(), 2);
            assert_eq!(parsed[0].seq, 1);
            assert_eq!(parsed[1].seq, 2);
        }
        other => panic!("expected body, got {other:?}"),
    }
}

#[tokio::test]
async fn sqlite_journal_jsonl_bounded_too_large_over_events() {
    let store = SqliteStore::open_in_memory().unwrap();
    let task = TaskId::parse("task-journal").unwrap();
    let op = OperationId::parse("op-journal").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();
    store
        .record_event_sequenced(
            &task,
            &op,
            10,
            bridge_core::orch::OrchEventKind::Progress {
                progress: bridge_core::orch::ProgressPayload::legacy("one"),
            },
        )
        .await
        .unwrap();
    store
        .record_event_sequenced(
            &task,
            &op,
            11,
            bridge_core::orch::OrchEventKind::Progress {
                progress: bridge_core::orch::ProgressPayload::legacy("two"),
            },
        )
        .await
        .unwrap();

    assert!(matches!(
        store.journal_jsonl_bounded(&task, 1, 10_000).await.unwrap(),
        bridge_core::task_store::JournalRead::TooLarge { events: 2, .. }
    ));
}

#[tokio::test]
async fn sqlite_journal_jsonl_bounded_too_large_over_bytes() {
    let store = SqliteStore::open_in_memory().unwrap();
    let task = TaskId::parse("task-journal").unwrap();
    let op = OperationId::parse("op-journal").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();
    store
        .record_event_sequenced(
            &task,
            &op,
            10,
            bridge_core::orch::OrchEventKind::Progress {
                progress: bridge_core::orch::ProgressPayload::legacy("one"),
            },
        )
        .await
        .unwrap();

    assert!(matches!(
        store.journal_jsonl_bounded(&task, 10, 1).await.unwrap(),
        bridge_core::task_store::JournalRead::TooLarge { events: 1, .. }
    ));
}

#[tokio::test]
async fn sqlite_node_checkpoint_nodes_metadata_only() {
    let store = SqliteStore::open_in_memory().unwrap();
    let task = TaskId::parse("task-artifact").unwrap();
    let op = OperationId::parse("op-artifact").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();

    store
        .put_node_checkpoint(
            &task,
            &NodeId::parse("legacy").unwrap(),
            "legacy output",
            true,
            10,
        )
        .await
        .unwrap();
    store
        .put_node_checkpoint_sequenced(
            &task,
            &NodeId::parse("later").unwrap(),
            &op,
            "later output",
            true,
            11,
            None,
        )
        .await
        .unwrap();

    let nodes = store.node_checkpoint_nodes(&task).await.unwrap();

    assert_eq!(
        nodes.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
        vec!["legacy", "later"]
    );
}

#[tokio::test]
async fn sqlite_node_checkpoint_output_too_large_single_statement() {
    let store = SqliteStore::open_in_memory().unwrap();
    let task = TaskId::parse("task-artifact").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();
    store
        .put_node_checkpoint(&task, &NodeId::parse("node-a").unwrap(), "abcdef", true, 10)
        .await
        .unwrap();

    let found = store
        .node_checkpoint_output(&task, &NodeId::parse("node-a").unwrap(), 6)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found,
        bridge_core::task_store::NodeCheckpointOutput::Found {
            output: "abcdef".into(),
            ok: true,
            usage: None,
            bytes: 6
        }
    );

    let too_large = store
        .node_checkpoint_output(&task, &NodeId::parse("node-a").unwrap(), 5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        too_large,
        bridge_core::task_store::NodeCheckpointOutput::TooLarge { bytes: 6 }
    );

    assert!(store
        .node_checkpoint_output(&task, &NodeId::parse("missing").unwrap(), 5)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn sqlite_node_checkpoint_output_huge_cap_does_not_wrap_negative() {
    // Regression: `max_bytes as i64` would wrap usize::MAX to -1, making the
    // `<= ?3` gate reject every artifact. Saturating to i64::MAX keeps small
    // outputs `Found` even under an absurd (config-reachable) cap.
    let store = SqliteStore::open_in_memory().unwrap();
    let task = TaskId::parse("task-artifact-huge").unwrap();
    store.create(&trec(task.as_str(), 1)).await.unwrap();
    store
        .put_node_checkpoint(&task, &NodeId::parse("node-a").unwrap(), "a", true, 10)
        .await
        .unwrap();

    let found = store
        .node_checkpoint_output(&task, &NodeId::parse("node-a").unwrap(), usize::MAX)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found,
        bridge_core::task_store::NodeCheckpointOutput::Found {
            output: "a".into(),
            ok: true,
            usage: None,
            bytes: 1
        }
    );
}

#[tokio::test]
async fn sqlite_turn_log_upserts_finished_then_usage_and_keeps_attempts_separate() {
    let store = SqliteStore::open_in_memory().unwrap();
    let first = TurnLogFinished {
        ctx: ctx("turn-a", 0),
        started_ms: 100,
        completed_ms: 250,
        latency: std::time::Duration::from_millis(150),
        ttft: Some(std::time::Duration::from_millis(12)),
        outcome: TurnOutcome::Failed(FailureClass::TimedOut),
    };
    store.upsert_turn_finished(&first).await.unwrap();
    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: first.ctx.clone(),
            finalization: TurnUsageFinalization::Usage(UsageSnapshot {
                used: Some(50),
                size: Some(1000),
                cost: Some(UsageCost {
                    amount: 0.42,
                    currency: "USD".to_string(),
                }),
                terminal: Some(TerminalUsage {
                    total_tokens: 12,
                    input_tokens: Some(5),
                    output_tokens: Some(7),
                    thought_tokens: Some(1),
                    cached_read_tokens: Some(2),
                    cached_write_tokens: Some(3),
                }),
                at_ms: 251,
            }),
        })
        .await
        .unwrap();

    let retry = TurnLogFinished {
        ctx: ctx("turn-b", 1),
        started_ms: 300,
        completed_ms: 450,
        latency: std::time::Duration::from_millis(150),
        ttft: None,
        outcome: TurnOutcome::Success,
    };
    store.upsert_turn_finished(&retry).await.unwrap();

    let rows = store.turn_log_rows().await.unwrap();
    assert_eq!(rows.len(), 2);
    let row = rows
        .iter()
        .find(|r| r.turn_id.as_str() == "turn-a")
        .unwrap();
    assert_eq!(row.session_id.as_str(), "ctx-1");
    assert_eq!(row.task_id.as_ref().unwrap().as_str(), "task-1");
    assert_eq!(row.workflow.as_deref(), Some("code-review"));
    assert_eq!(row.node.as_deref(), Some("reviewer"));
    assert_eq!(row.attempt, 0);
    assert_eq!(row.outcome.as_deref(), Some("failed"));
    assert_eq!(row.failure_class.as_deref(), Some("timed_out"));
    assert_eq!(row.input_tokens, Some(5));
    assert_eq!(row.output_tokens, Some(7));
    assert_eq!(row.thought_tokens, Some(1));
    assert_eq!(row.cached_read_tokens, Some(2));
    assert_eq!(row.cached_write_tokens, Some(3));
    assert_eq!(row.cost_amount, Some(0.42));
    assert_eq!(row.cost_currency.as_deref(), Some("USD"));
    assert_eq!(
        row.traceparent.as_ref().unwrap().to_header_value(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    );
    assert!(rows
        .iter()
        .any(|r| r.turn_id.as_str() == "turn-b" && r.attempt == 1));
}

#[tokio::test]
async fn sqlite_duplicate_usage_finalization_is_idempotent() {
    let store = SqliteStore::open_in_memory().unwrap();
    let base = TurnLogFinished {
        ctx: ctx("turn-duplicate-finalization", 0),
        started_ms: 100,
        completed_ms: 200,
        latency: std::time::Duration::from_millis(100),
        ttft: Some(std::time::Duration::from_millis(10)),
        outcome: TurnOutcome::Success,
    };
    store.upsert_turn_finished(&base).await.unwrap();

    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: base.ctx.clone(),
            finalization: TurnUsageFinalization::Usage(UsageSnapshot {
                used: None,
                size: None,
                cost: Some(UsageCost {
                    amount: 1.23,
                    currency: "USD".to_string(),
                }),
                terminal: Some(TerminalUsage {
                    total_tokens: 12,
                    input_tokens: Some(6),
                    output_tokens: Some(6),
                    thought_tokens: Some(2),
                    cached_read_tokens: Some(0),
                    cached_write_tokens: None,
                }),
                at_ms: 205,
            }),
        })
        .await
        .unwrap();

    store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: base.ctx.clone(),
            finalization: TurnUsageFinalization::Usage(UsageSnapshot {
                used: None,
                size: None,
                cost: Some(UsageCost {
                    amount: 9.99,
                    currency: "EUR".to_string(),
                }),
                terminal: Some(TerminalUsage {
                    total_tokens: 200,
                    input_tokens: Some(100),
                    output_tokens: Some(100),
                    thought_tokens: None,
                    cached_read_tokens: None,
                    cached_write_tokens: None,
                }),
                at_ms: 210,
            }),
        })
        .await
        .unwrap();

    let row = store
        .turn_log_rows()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.turn_id.as_str() == "turn-duplicate-finalization")
        .unwrap();
    assert_eq!(row.input_tokens, Some(6));
    assert_eq!(row.output_tokens, Some(6));
    assert_eq!(row.thought_tokens, Some(2));
    assert_eq!(row.cached_read_tokens, Some(0));
    assert_eq!(row.cost_amount, Some(1.23));
    assert_eq!(row.cost_currency.as_deref(), Some("USD"));
    assert!(row.usage_finalized_ms.is_some());
    assert_eq!(row.usage_finalization_kind, "usage");
}

#[tokio::test]
async fn sqlite_turn_log_row_lookup() {
    let store = SqliteStore::open_in_memory().unwrap();
    write_sqlite_turn(
        &store,
        ctx_for("turn-a", "ctx-a", "task-a", 0),
        20,
        2,
        4,
        Some(("USD", 0.25)),
    )
    .await;

    let row = store
        .turn_log_row(&TurnId::parse("turn-a").unwrap())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(row.turn_id.as_str(), "turn-a");
    assert_eq!(row.session_id.as_str(), "ctx-a");
    assert_eq!(row.task_id.as_ref().unwrap().as_str(), "task-a");
    assert_eq!(row.input_tokens, Some(2));
    assert_eq!(row.output_tokens, Some(4));
    assert_eq!(row.cost_currency.as_deref(), Some("USD"));
    assert_eq!(
        row.traceparent.unwrap().to_header_value(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    );

    assert!(store
        .turn_log_row(&TurnId::parse("missing").unwrap())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn sqlite_turn_log_rows_for_task_orders_and_limits() {
    let store = SqliteStore::open_in_memory().unwrap();
    write_sqlite_turn(
        &store,
        ctx_for("turn-c", "ctx-a", "task-a", 0),
        30,
        1,
        1,
        None,
    )
    .await;
    write_sqlite_turn(
        &store,
        ctx_for("turn-a", "ctx-a", "task-a", 0),
        10,
        1,
        1,
        None,
    )
    .await;
    write_sqlite_turn(
        &store,
        ctx_for("turn-b", "ctx-a", "task-a", 0),
        20,
        1,
        1,
        None,
    )
    .await;
    write_sqlite_turn(
        &store,
        ctx_for("turn-x", "ctx-a", "task-x", 0),
        5,
        1,
        1,
        None,
    )
    .await;

    let rows = store
        .turn_log_rows_for_task(&TaskId::parse("task-a").unwrap(), 2)
        .await
        .unwrap();

    assert_eq!(
        rows.iter().map(|r| r.turn_id.as_str()).collect::<Vec<_>>(),
        vec!["turn-a", "turn-b"]
    );
}

#[tokio::test]
async fn sqlite_turn_log_usage_for_task_sums_all_rows() {
    let store = SqliteStore::open_in_memory().unwrap();
    for i in 0..513 {
        write_sqlite_turn(
            &store,
            ctx_for(&format!("turn-{i:03}"), "ctx-a", "task-a", 0),
            i,
            2,
            3,
            Some(("USD", 0.01)),
        )
        .await;
    }

    let agg = store
        .turn_log_usage_for_task(&TaskId::parse("task-a").unwrap())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(agg.rows, 513);
    assert_eq!(agg.input_tokens, Some(1026));
    assert_eq!(agg.output_tokens, Some(1539));
    assert_eq!(agg.thought_tokens, Some(513));
    assert_eq!(agg.cached_read_tokens, Some(1026));
    assert_eq!(agg.cached_write_tokens, None);
    assert_eq!(agg.cost.as_ref().unwrap().currency, "USD");
    assert!((agg.cost.as_ref().unwrap().amount - 5.13).abs() < 0.000_001);
    assert_eq!(agg.at_ms, 512);
}

#[tokio::test]
async fn sqlite_turn_log_usage_for_task_cost_none_on_mixed_currency() {
    let store = SqliteStore::open_in_memory().unwrap();
    write_sqlite_turn(
        &store,
        ctx_for("turn-usd", "ctx-a", "task-a", 0),
        10,
        2,
        3,
        Some(("USD", 0.10)),
    )
    .await;
    write_sqlite_turn(
        &store,
        ctx_for("turn-eur", "ctx-a", "task-a", 0),
        20,
        5,
        7,
        Some(("EUR", 0.20)),
    )
    .await;

    let agg = store
        .turn_log_usage_for_task(&TaskId::parse("task-a").unwrap())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(agg.input_tokens, Some(7));
    assert_eq!(agg.output_tokens, Some(10));
    assert!(agg.cost.is_none());
}

#[tokio::test]
async fn sqlite_turn_log_usage_for_task_preserves_partial_split_and_reported_total() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("turn-log-partial.sqlite");
    let task = TaskId::parse("task-partial").unwrap();

    {
        let store = SqliteStore::open(&db).unwrap();
        let ctx = ctx_for("turn-partial", "ctx-p", "task-partial", 0);
        store
            .upsert_turn_finished(&sqlite_finished(ctx.clone(), 100))
            .await
            .unwrap();
        store
            .finalize_turn_usage(&TurnLogFinalized {
                ctx,
                finalization: TurnUsageFinalization::Usage(UsageSnapshot {
                    terminal: Some(TerminalUsage {
                        total_tokens: 321,
                        input_tokens: None,
                        output_tokens: Some(21),
                        thought_tokens: None,
                        cached_read_tokens: None,
                        cached_write_tokens: None,
                    }),
                    at_ms: 100,
                    ..Default::default()
                }),
            })
            .await
            .unwrap();
    }

    let reopened = SqliteStore::open(&db).unwrap();
    let agg = reopened
        .turn_log_usage_for_task(&task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(agg.total_tokens, Some(321));
    assert_eq!(agg.input_tokens, None);
    assert_eq!(agg.output_tokens, Some(21));

    // Adding a second turn with explicit input=0 must keep aggregate input_tokens=None
    // because turn 1 omitted input_tokens (mixed completeness must not collapse to Some(0)).
    let ctx2 = ctx_for("turn-zero", "ctx-p", "task-partial", 1);
    reopened
        .upsert_turn_finished(&sqlite_finished(ctx2.clone(), 200))
        .await
        .unwrap();
    reopened
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: ctx2,
            finalization: TurnUsageFinalization::Usage(UsageSnapshot {
                terminal: Some(TerminalUsage {
                    total_tokens: 21,
                    input_tokens: Some(0),
                    output_tokens: Some(21),
                    thought_tokens: None,
                    cached_read_tokens: None,
                    cached_write_tokens: None,
                }),
                at_ms: 200,
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    let mixed = reopened
        .turn_log_usage_for_task(&task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mixed.total_tokens, Some(342));
    assert_eq!(mixed.input_tokens, None);
    assert_eq!(mixed.output_tokens, Some(42));
}

#[tokio::test]
async fn sqlite_checkpoint_and_journal_partial_usage_stay_v053_rollback_readable() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("workflow-partial-rollback.sqlite");
    let task = TaskId::parse("task-wf-partial").unwrap();
    let node = NodeId::parse("node-a").unwrap();
    let partial = UsageSnapshot {
        terminal: Some(TerminalUsage {
            total_tokens: 321,
            input_tokens: None,
            output_tokens: Some(21),
            thought_tokens: None,
            cached_read_tokens: None,
            cached_write_tokens: None,
        }),
        at_ms: 100,
        ..Default::default()
    };

    {
        let store = SqliteStore::open(&db).unwrap();
        let mut rec = trec(task.as_str(), 100);
        rec.status = TaskRecordStatus::Working;
        store.create(&rec).await.unwrap();
        let op = bridge_core::ids::OperationId::parse("op-wf-partial").unwrap();
        store
            .put_node_checkpoint_sequenced(&task, &node, &op, "ok", true, 100, Some(&partial))
            .await
            .unwrap();
    }

    // Verify raw persisted checkpoint usage_json and journal event_json
    // decode under a v0.5.3 reader (which requires non-optional inputTokens/outputTokens).
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct V053Terminal {
        #[allow(dead_code)]
        total_tokens: u64,
        #[allow(dead_code)]
        input_tokens: u64,
        #[allow(dead_code)]
        output_tokens: u64,
    }
    #[derive(serde::Deserialize)]
    struct V053Usage {
        #[serde(default)]
        terminal: Option<V053Terminal>,
    }
    let conn = rusqlite::Connection::open(&db).unwrap();
    let cp_usage_json: String = conn
        .query_row(
            "SELECT usage_json FROM task_node_checkpoints WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    let parsed_cp: V053Usage = serde_json::from_str(&cp_usage_json)
        .expect("v0.5.3 reader must decode checkpoint usage_json");
    assert!(parsed_cp.terminal.is_none());

    let event_json: String = conn
        .query_row(
            "SELECT event_json FROM task_journal WHERE task_id=?1 LIMIT 1",
            rusqlite::params![task.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    let ev_val: serde_json::Value = serde_json::from_str(&event_json).unwrap();
    let parsed_ev_usage: V053Usage = serde_json::from_value(ev_val["usage"].clone())
        .expect("v0.5.3 reader must decode journal NodeDone usage");
    assert!(parsed_ev_usage.terminal.is_none());

    // Current reader reopens and recovers exact partial TerminalUsage.
    let reopened = SqliteStore::open(&db).unwrap();
    let cps = reopened.node_checkpoints(&task).await.unwrap();
    assert_eq!(cps.len(), 1);
    assert_eq!(cps[0].3, Some(partial));
}

#[tokio::test]
async fn sqlite_latest_turn_log_row_for_session_returns_latest() {
    let store = SqliteStore::open_in_memory().unwrap();
    write_sqlite_turn(
        &store,
        ctx_for("turn-old", "ctx-a", "task-a", 0),
        10,
        1,
        1,
        None,
    )
    .await;
    write_sqlite_turn(
        &store,
        ctx_for("turn-new", "ctx-a", "task-a", 0),
        20,
        1,
        1,
        None,
    )
    .await;
    write_sqlite_turn(
        &store,
        ctx_for("turn-other", "ctx-b", "task-a", 0),
        30,
        1,
        1,
        None,
    )
    .await;

    let row = store
        .latest_turn_log_row_for_session(&ContextId::parse("ctx-a").unwrap())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(row.turn_id.as_str(), "turn-new");
}

#[tokio::test]
async fn sqlite_finalize_turn_usage_unknown_turn_returns_error() {
    let store = SqliteStore::open_in_memory().unwrap();
    let err = store
        .finalize_turn_usage(&TurnLogFinalized {
            ctx: ctx("missing-turn", 0),
            finalization: TurnUsageFinalization::Usage(UsageSnapshot {
                used: None,
                size: None,
                cost: None,
                terminal: None,
                at_ms: 0,
            }),
        })
        .await
        .unwrap_err();
    assert!(matches!(err, BridgeError::StoreFailure));
}

#[tokio::test]
async fn create_sets_birth_flag_and_fold_inputs_consistent() {
    let store = SqliteStore::open_in_memory().unwrap();
    let t = TaskId::parse("task-b").unwrap();
    store.create(&trec("task-b", 1)).await.unwrap();
    let a = bridge_core::ids::NodeId::parse("a").unwrap();
    let op = OperationId::parse("op-task-b").unwrap();
    store.record_node_started(&t, &a, &op, 1).await.unwrap();
    store
        .put_node_checkpoint_sequenced(&t, &a, &op, "oA", true, 2, None)
        .await
        .unwrap();

    let fi = store.journal_fold_inputs(&t).await.unwrap();
    assert!(fi.complete_from_birth);
    assert_eq!(fi.events.len(), 2);
    assert_eq!(fi.scalars.cut_seq, 2);
}

async fn duplicate_sequenced_checkpoint_is_write_once<S: bridge_core::task_store::TaskStore>(
    store: S,
) {
    use bridge_core::ids::{NodeId, OperationId};
    let t = TaskId::parse("task-dup-seq").unwrap();
    store.create(&trec("task-dup-seq", 1)).await.unwrap();
    let a = NodeId::parse("a").unwrap();
    let op = OperationId::parse("op-task-dup-seq").unwrap();
    let first = store
        .put_node_checkpoint_sequenced(&t, &a, &op, "first", true, 1, None)
        .await
        .unwrap();
    let duplicate = store
        .put_node_checkpoint_sequenced(&t, &a, &op, "second", true, 2, None)
        .await;
    assert!(duplicate.is_err());
    let snap = store.progress_snapshot(&t).await.unwrap();
    assert_eq!(snap.checkpoints.len(), 1);
    assert_eq!(snap.checkpoints[0].1, "first");
    assert_eq!(snap.checkpoints[0].3, first);
    let evs = store.journal_from(&t, -1).await.unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].seq, first);
}

#[tokio::test]
async fn sqlite_duplicate_sequenced_checkpoint_is_write_once() {
    duplicate_sequenced_checkpoint_is_write_once(SqliteStore::open_in_memory().unwrap()).await;
}

#[tokio::test]
async fn memory_duplicate_sequenced_checkpoint_is_write_once() {
    duplicate_sequenced_checkpoint_is_write_once(bridge_core::task_store::MemoryTaskStore::new())
        .await;
}

#[tokio::test]
async fn null_seq_legacy_checkpoint_is_seq_zero() {
    let s = SqliteStore::open_in_memory().unwrap();
    use bridge_core::ids::NodeId;
    let t = TaskId::parse("t").unwrap();
    s.create(&trec("t", 1)).await.unwrap();
    // Use the legacy (no-seq) put_node_checkpoint to insert without a seq.
    s.put_node_checkpoint(&t, &NodeId::parse("old").unwrap(), "O", true, 1)
        .await
        .unwrap();
    let snap = s.progress_snapshot(&t).await.unwrap();
    assert_eq!(
        snap.checkpoints
            .iter()
            .find(|c| c.0.as_str() == "old")
            .unwrap()
            .3,
        0
    );
}

#[tokio::test]
async fn seq_continues_across_resume_seed() {
    let s = SqliteStore::open_in_memory().unwrap();
    use bridge_core::ids::NodeId;
    let t = TaskId::parse("t").unwrap();
    s.create(&trec("t", 1)).await.unwrap();
    let op = OperationId::parse("op-t").unwrap();
    let a = s
        .put_node_checkpoint_sequenced(&t, &NodeId::parse("a").unwrap(), &op, "A", true, 1, None)
        .await
        .unwrap();
    let b = s
        .record_node_started(&t, &NodeId::parse("b").unwrap(), &op, 2)
        .await
        .unwrap();
    assert!(b > a, "seq continues across a resumed run, not reset");
}

#[tokio::test]
async fn file_backed_open_sets_wal_synchronous_busy_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pragmas.db");
    let s = SqliteStore::open(&path).unwrap();
    let conn = s.conn.lock().unwrap();
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "wal");
    let synchronous: i64 = conn
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .unwrap();
    assert_eq!(synchronous, 1);
    let busy_timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .unwrap();
    assert_eq!(busy_timeout, 5000);
}

#[tokio::test]
async fn in_memory_open_sets_busy_timeout_only() {
    let s = SqliteStore::open_in_memory().unwrap();
    let conn = s.conn.lock().unwrap();
    let busy_timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .unwrap();
    assert_eq!(busy_timeout, 5000);
}
