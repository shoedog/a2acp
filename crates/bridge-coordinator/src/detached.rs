// reattach.rs — per-task in-memory broadcast hub + wire types for streaming reattach.
// Consumed by Task 4 (DetachedProgressSink publishes) and Tasks 7-9 (SubscribeToTask reads).

use bridge_core::orch::{OrchEventKind, PlanEntry, TerminalStatus};
use serde::Serialize;
use tokio::sync::broadcast;

/// Whether this frame comes from a historical snapshot replay or from live streaming.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Snapshot,
    Live,
}

/// Serializable mirror of bridge_workflow::executor::WorkflowOutcome (which is not Serialize).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOutcome {
    Completed,
    CompletedDegraded,
    Failed,
    Canceled,
}

impl TerminalOutcome {
    pub fn from_workflow(o: &bridge_workflow::executor::WorkflowOutcome) -> Self {
        use bridge_workflow::executor::WorkflowOutcome as W;
        // Real variants (executor.rs:35-39): unit Completed, Failed, Canceled — no payloads.
        match o {
            W::Completed => Self::Completed,
            W::CompletedDegraded => Self::CompletedDegraded,
            W::Failed => Self::Failed,
            W::Canceled => Self::Canceled,
        }
    }
}

/// The payload shape of a single progress frame on the broadcast channel.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FrameKind {
    AttemptLocator {
        execution_id: String,
        attempt_id: String,
        ordinal: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_attempt_id: Option<String>,
    },
    TelemetryUnavailable {
        reason: bridge_core::workflow_history::LedgerUnavailableReason,
    },
    Plan {
        entries: Vec<PlanEntry>,
    },
    ToolCall {
        tool_call_id: String,
        title: String,
        #[serde(rename = "tool_kind")]
        kind: String,
        status: String,
        locations: Vec<String>,
        content_preview: Option<String>,
    },
    ToolCallUpdate {
        tool_call_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(rename = "tool_kind", skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        locations: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        content_preview: Option<String>,
    },
    NodeStarted {
        node: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        selection: Option<bridge_core::domain::EffectiveConfig>,
    },
    NodeFinished {
        node: String,
        ok: bool,
        output: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "bridge_core::orch::served_opt_usage_snapshot"
        )]
        usage: Option<bridge_core::orch::UsageSnapshot>,
        #[serde(skip_serializing_if = "Option::is_none")]
        terminal_json: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        policy_trigger_json: Option<String>,
    },
    SnapshotComplete,
    Terminal {
        outcome: TerminalOutcome,
        output: String,
    },
}

/// A single wire frame carried over the broadcast channel and serialized to SSE.
///
/// `kind` is `#[serde(flatten)]` so the internally-tagged `FrameKind` discriminator
/// lands at the TOP level of the JSON (`{"v":1,"seq":5,"phase":"live","kind":"node_finished",
/// "node":"a","ok":true,"output":"o"}`) rather than nested as `"kind":{"kind":...}`. This is
/// the locked SSE wire contract (serialize-only; the bridge never deserializes this type).
#[derive(Clone, Debug, Serialize)]
pub struct WorkflowProgressFrame {
    pub v: u8,
    pub seq: i64,
    pub phase: Phase,
    #[serde(flatten)]
    pub kind: FrameKind,
}

pub fn project_orch_frame(
    kind: &OrchEventKind,
    phase: Phase,
    seq: i64,
) -> Option<WorkflowProgressFrame> {
    let kind = match kind {
        OrchEventKind::NodeStarted { node, selection } => FrameKind::NodeStarted {
            node: node.clone(),
            selection: selection.clone(),
        },
        OrchEventKind::NodeFinished {
            node,
            ok,
            output,
            usage,
            terminal_json,
            policy_trigger_json,
        } => FrameKind::NodeFinished {
            node: node.clone(),
            ok: *ok,
            output: output.clone(),
            usage: usage.clone(),
            terminal_json: terminal_json.clone(),
            policy_trigger_json: policy_trigger_json.clone(),
        },
        OrchEventKind::Terminal { status, output } => FrameKind::Terminal {
            outcome: match status {
                TerminalStatus::Completed => TerminalOutcome::Completed,
                TerminalStatus::Failed { .. } => TerminalOutcome::Failed,
                TerminalStatus::Canceled => TerminalOutcome::Canceled,
            },
            output: output.clone(),
        },
        OrchEventKind::Progress { .. }
        | OrchEventKind::Usage { .. }
        | OrchEventKind::HarvestSanitizationDecision { .. } => return None,
        OrchEventKind::Plan { entries } => FrameKind::Plan {
            entries: entries.clone(),
        },
        OrchEventKind::ToolCall {
            tool_call_id,
            title,
            kind,
            status,
            locations,
            content,
        } => FrameKind::ToolCall {
            tool_call_id: tool_call_id.clone(),
            title: title.clone(),
            kind: kind.clone(),
            status: status.clone(),
            locations: locations.clone(),
            content_preview: content.as_ref().map(|c| c.preview.clone()),
        },
        OrchEventKind::ToolCallUpdate {
            tool_call_id,
            title,
            kind,
            status,
            locations,
            content,
        } => FrameKind::ToolCallUpdate {
            tool_call_id: tool_call_id.clone(),
            title: title.clone(),
            kind: kind.clone(),
            status: status.clone(),
            locations: locations.clone(),
            content_preview: content.as_ref().map(|c| c.preview.clone()),
        },
    };

    Some(WorkflowProgressFrame {
        v: 1,
        seq,
        phase,
        kind,
    })
}

/// Per-task in-memory broadcast hub. Wraps a `tokio::sync::broadcast` channel so
/// the DetachedProgressSink (publisher) and SubscribeToTask handler (subscriber)
/// can communicate progress frames without sharing a lock.
pub struct TaskProgressHub {
    tx: broadcast::Sender<WorkflowProgressFrame>,
    terminal_published: std::sync::atomic::AtomicBool,
}

impl TaskProgressHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            tx,
            terminal_published: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<WorkflowProgressFrame> {
        self.tx.subscribe()
    }

    /// True only after summary/marker finalization has reached the terminal
    /// transport projection point. Reattach uses this latch to distinguish a
    /// primary terminal row that is still inside the finalization barrier.
    pub fn terminal_published(&self) -> bool {
        self.terminal_published
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Publish a frame best-effort: if no receivers are listening the send is silently dropped.
    pub fn publish(&self, f: WorkflowProgressFrame) {
        if matches!(&f.kind, FrameKind::Terminal { .. }) {
            self.terminal_published
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let _ = self.tx.send(f);
    }
}

impl Default for TaskProgressHub {
    fn default() -> Self {
        Self::new()
    }
}

// One drain over the workflow stream, parameterized by a sink. The streaming
// producer (SSE) and the detached runner (TaskStore) share the drain, the
// WorkflowOutcome mapping, and the no-terminal guard — they differ only in sink.

use bridge_core::error::BridgeError;
use bridge_core::{accounting::AccountingV1, translator::AccountingFailureV1};
use bridge_workflow::accounting::WorkflowAccountingInvocationV1;
use bridge_workflow::executor::{
    WorkflowCleanupDisposition, WorkflowEvent, WorkflowOutcome, WorkflowStream,
};
use futures::StreamExt;

/// A sink consumes the workflow's events. Intermediate node events are optional
/// (the detached sink persists each node_finished as a checkpoint in W3b); terminal is also required.
#[allow(
    clippy::too_many_arguments,
    reason = "the method mirrors the stable WorkflowEvent::NodeFinished field set; async_trait emits the lint twice"
)]
#[async_trait::async_trait]
pub trait WorkflowSink: Send {
    async fn node_started(&mut self, _node: &str) -> Result<(), BridgeError> {
        Ok(())
    }
    async fn node_started_with_selection(
        &mut self,
        node: &str,
        _selection: Option<&bridge_core::domain::EffectiveConfig>,
    ) -> Result<(), BridgeError> {
        self.node_started(node).await
    }
    async fn node_finished(
        &mut self,
        _node: &str,
        _ok: bool,
        _output: &str,
        _usage: Option<&bridge_core::orch::UsageSnapshot>,
        _terminal_json: Option<&str>,
        _policy_trigger_json: Option<&str>,
        _policy_trigger_barrier_result: Option<
            &bridge_workflow::fanout::PolicyTriggerBarrierResultV1,
        >,
    ) -> Result<(), BridgeError> {
        Ok(())
    }
    async fn cleanup_observed(
        &mut self,
        _disposition: WorkflowCleanupDisposition,
        _duration_ms: u64,
    ) -> Result<(), BridgeError> {
        Ok(())
    }
    async fn terminal(
        &mut self,
        outcome: WorkflowOutcome,
        output: String,
    ) -> Result<(), BridgeError>;
    async fn error(&mut self, _err: BridgeError) -> Result<(), BridgeError> {
        Ok(())
    }
}

/// Drive the stream into the sink. Returns `true` if a terminal event was seen
/// (the caller handles the no-terminal case per its own sink semantics).
/// Returns `Err` on the first sink error, aborting the drain.
pub async fn drain_workflow<S: WorkflowSink>(
    stream: WorkflowStream,
    sink: &mut S,
) -> Result<bool, BridgeError> {
    drain_workflow_inner(stream, sink, None).await
}

/// Drain every in-flight event while retaining the first typed failure. The final
/// detached task projection receives both its original and persistence causes.
async fn drain_accounted_workflow<S: WorkflowSink>(
    mut stream: bridge_workflow::executor::WorkflowAccountingStreamV1,
    sink: &mut S,
    cancel: CancellationToken,
) -> Result<bool, AccountingFailureV1> {
    let mut terminal_seen = false;
    let mut failure = None;
    while let Some(item) = stream.next().await {
        if failure.is_some() {
            continue;
        }
        let result = match item {
            Ok(event) => drain_workflow(Box::pin(futures::stream::iter([Ok(event)])), sink)
                .await
                .map_err(AccountingFailureV1::from),
            Err(error) => Err(error),
        };
        match result {
            Ok(terminal) => terminal_seen |= terminal,
            Err(error) => {
                failure = Some(error);
                cancel.cancel();
            }
        }
    }
    failure.map_or(Ok(terminal_seen), Err)
}

/// Detached-owner drain: preserve the first sink error, cancel the workflow,
/// and keep polling until every already-in-flight node reaches its prompt/drain
/// cleanup and rich-sink flush path. No further sink calls occur after the
/// first error, so durable writes remain fail-closed while sibling ownership is
/// still settled.
pub async fn drain_workflow_cancel_on_sink_error<S: WorkflowSink>(
    stream: WorkflowStream,
    sink: &mut S,
    cancel: CancellationToken,
) -> Result<bool, BridgeError> {
    drain_workflow_inner(stream, sink, Some(cancel)).await
}

async fn drain_workflow_inner<S: WorkflowSink>(
    mut stream: WorkflowStream,
    sink: &mut S,
    cancel_on_error: Option<CancellationToken>,
) -> Result<bool, BridgeError> {
    let mut terminal_seen = false;
    let mut first_error = None;
    while let Some(item) = stream.next().await {
        if first_error.is_some() {
            continue;
        }
        let result = match item {
            Ok(WorkflowEvent::NodeStarted { node, selection }) => {
                sink.node_started_with_selection(node.as_str(), selection.as_ref())
                    .await
            }
            Ok(WorkflowEvent::NodeFinished {
                node,
                ok,
                output,
                usage,
                terminal_json,
                policy_trigger_json,
                policy_trigger_barrier_result,
            }) => {
                sink.node_finished(
                    node.as_str(),
                    ok,
                    &output,
                    usage.as_ref(),
                    terminal_json.as_deref(),
                    policy_trigger_json.as_deref(),
                    policy_trigger_barrier_result.as_ref(),
                )
                .await
            }
            Ok(WorkflowEvent::CleanupObserved {
                disposition,
                duration_ms,
            }) => sink.cleanup_observed(disposition, duration_ms).await,
            Ok(WorkflowEvent::Terminal { outcome, output }) => {
                let result = sink.terminal(outcome, output).await;
                if result.is_ok() {
                    terminal_seen = true;
                }
                result
            }
            Err(e) => sink.error(e).await,
        };
        if let Err(error) = result {
            let Some(cancel) = cancel_on_error.as_ref() else {
                return Err(error);
            };
            first_error = Some(error);
            cancel.cancel();
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(terminal_seen),
    }
}

/// Unix-ms timestamp (server-side; `bridge-core` forbids `Date::now`, the server does not).
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

use bridge_core::ids::{NodeId, OperationId, TaskId};
use bridge_core::ports::{RichEventSink, RichEventSinkFactory};
use bridge_core::task_store::{ResumeClaim, TaskRecord, TaskRecordStatus, TaskStore};
use bridge_workflow::executor::{
    PolicyTriggerBarrier, PromptDispatchBarrier, StructuredNodeSeedV1, StructuredWorkflowSeedV1,
    WorkflowDiagnosticContext, WorkflowExecutor, WorkflowRunContext,
};
use bridge_workflow::graph::WorkflowGraph;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct DetachedDeps {
    pub task_store: Arc<dyn TaskStore>,
    pub executor: Option<Arc<WorkflowExecutor>>,
    pub workflows: Arc<HashMap<bridge_core::ids::WorkflowId, Arc<WorkflowGraph>>>,
    pub workflow_cancels: Arc<Mutex<HashMap<TaskId, CancellationToken>>>,
    pub progress_hubs: Arc<Mutex<HashMap<TaskId, Arc<TaskProgressHub>>>>,
    pub clock: Arc<dyn crate::clock::Clock>,
    pub observer: Arc<dyn bridge_core::ports::Observer>,
    pub workflow_history: Option<
        Result<
            Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
            bridge_core::workflow_history::LedgerUnavailableReason,
        >,
    >,
    pub workflow_admission: Option<Arc<bridge_workflow::admission::WorkflowAdmissionV1>>,
}

/// Sticky, process-local telemetry degradation paired with the best-effort durable
/// locator marker. Once set it cannot be cleared by a later successful write.
#[derive(Clone, Default)]
pub struct AttemptTelemetryState {
    reason: Arc<std::sync::Mutex<Option<bridge_core::workflow_history::LedgerUnavailableReason>>>,
}

impl AttemptTelemetryState {
    pub fn record(&self, reason: bridge_core::workflow_history::LedgerUnavailableReason) {
        let mut slot = self
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(reason);
        }
    }

    pub fn reason(&self) -> Option<bridge_core::workflow_history::LedgerUnavailableReason> {
        *self
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Clone)]
pub struct TerminalSummaryBarrier {
    inner: Arc<TerminalSummaryBarrierInner>,
}

struct TerminalSummaryBarrierInner {
    history: Option<Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>>,
    telemetry: AttemptTelemetryState,
    task_store: Arc<dyn TaskStore>,
    task: TaskId,
    identity: bridge_core::ids::AttemptIdentity,
    clock: Arc<dyn bridge_core::attempt_activity::MonotonicClock>,
    queue_ms: u64,
    completion: WorkflowCompletionGuard,
    attempt_telemetry: Arc<bridge_core::attempt_activity::AttemptTelemetrySinkFactory>,
}

struct WorkflowCompletionGuard {
    observer: Arc<dyn bridge_core::ports::Observer>,
    identity: bridge_core::ids::AttemptIdentity,
    workflow: String,
    settled: std::sync::atomic::AtomicBool,
}

struct TerminalBarrierSettlement {
    telemetry_unavailable: Option<bridge_core::workflow_history::LedgerUnavailableReason>,
    projection_ready: bool,
}

struct TerminalProjectionCommit {
    seq: i64,
    telemetry_unavailable: Option<bridge_core::workflow_history::LedgerUnavailableReason>,
    workflow_outcome: bridge_core::execution_policy::WorkflowDurableOutcomeV1,
    output: String,
}

pub fn structured_node_counts_v1<'a>(
    terminals: impl IntoIterator<Item = &'a bridge_core::execution_policy::NodeTerminalV1>,
) -> Result<bridge_core::workflow_history::NodeCounts, BridgeError> {
    use bridge_core::execution_policy::{
        NodeCleanupDispositionV1 as Cleanup, NodePrimaryDispositionV1 as Primary,
    };
    let mut counts = bridge_core::workflow_history::NodeCounts::default();
    for terminal in terminals {
        match terminal.primary {
            Primary::Completed => {
                counts.completed = counts
                    .completed
                    .checked_add(1)
                    .ok_or(BridgeError::InvalidStateTransition)?;
            }
            Primary::Failed | Primary::TimedOut => {
                counts.failed = counts
                    .failed
                    .checked_add(1)
                    .ok_or(BridgeError::InvalidStateTransition)?;
            }
            Primary::CanceledWorkflow | Primary::CanceledPolicy | Primary::CanceledNode => {
                counts.canceled = counts
                    .canceled
                    .checked_add(1)
                    .ok_or(BridgeError::InvalidStateTransition)?;
            }
            Primary::SkippedDependency | Primary::NotStartedPolicy | Primary::InterruptedLegacy => {
            }
            Primary::Deadline => return Err(BridgeError::InvalidStateTransition),
        }
        if matches!(
            terminal.cleanup.disposition,
            Cleanup::Failed | Cleanup::UnknownLegacy
        ) {
            counts.cleanup_partial = counts
                .cleanup_partial
                .checked_add(1)
                .ok_or(BridgeError::InvalidStateTransition)?;
        }
    }
    Ok(counts)
}

pub fn structured_history_reservation_v1(
    reservation: bridge_core::workflow_history::AttemptReservation,
    run_spec: &bridge_workflow::run_spec::WorkflowRunSpecV1,
) -> Result<bridge_core::workflow_history::AttemptReservationV2, BridgeError> {
    let mut nodes = run_spec
        .graph
        .nodes
        .iter()
        .map(|node| node.id.clone())
        .collect::<Vec<_>>();
    nodes.sort();
    let expected_node_count =
        u32::try_from(nodes.len()).map_err(|_| BridgeError::InvalidStateTransition)?;
    let nodes = nodes
        .into_iter()
        .enumerate()
        .map(|(ordinal, node)| {
            Ok(bridge_core::workflow_history::HistoryNodeReservationV1 {
                node,
                sorted_ordinal: u32::try_from(ordinal)
                    .map_err(|_| BridgeError::InvalidStateTransition)?,
            })
        })
        .collect::<Result<Vec<_>, BridgeError>>()?;
    let controls_json = String::from_utf8(
        run_spec
            .controls
            .encode_canonical()
            .map_err(|_| BridgeError::InvalidStateTransition)?,
    )
    .map_err(|_| BridgeError::InvalidStateTransition)?;
    let structured = bridge_core::workflow_history::AttemptReservationV2 {
        schema_version: bridge_core::workflow_history::WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
        reservation,
        controls_json,
        controls_fingerprint: run_spec.controls_fingerprint.clone(),
        expected_node_count,
        nodes,
    };
    structured
        .validate()
        .map_err(|_| BridgeError::InvalidStateTransition)?;
    Ok(structured)
}

pub fn detached_v3_attempt_reservation(
    authority: &bridge_workflow::admission::AdmittedWorkflowRunV1,
    snapshot: &bridge_workflow::run_spec::WorkflowSnapshotV3,
    started_ms: i64,
) -> Result<bridge_core::workflow_history::AttemptReservationV3, BridgeError> {
    use bridge_core::execution_policy::DeadlineActivationV2;
    use bridge_core::workflow_history::{
        AttemptReservation, AttemptReservationV3, ExecutionSurface, HistoryNodeReservationV3,
        WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
    };

    snapshot
        .validate()
        .map_err(|_| BridgeError::InvalidStateTransition)?;
    bridge_workflow::admission::verify_fresh_r2f1b_admission_v1(authority)
        .map_err(|_| BridgeError::InvalidStateTransition)?;
    let Some(r2f1b) = authority.r2f1b.as_ref() else {
        return Err(BridgeError::InvalidStateTransition);
    };
    if started_ms <= 0
        || snapshot.attempt.ordinal != 0
        || snapshot.attempt.parent_attempt_id.is_some()
        || snapshot.delivery_spec != *authority.run_spec
        || r2f1b.attempt != snapshot.attempt
        || r2f1b.contract != snapshot.r2f1b
        || snapshot.r2f1b.activation != DeadlineActivationV2::AutomaticR2f1b
    {
        return Err(BridgeError::InvalidStateTransition);
    }

    let task = TaskId::parse(snapshot.attempt.execution_id.as_str())?;
    let controls_json = String::from_utf8(
        snapshot
            .delivery_spec
            .controls
            .encode_canonical()
            .map_err(|_| BridgeError::InvalidStateTransition)?,
    )
    .map_err(|_| BridgeError::InvalidStateTransition)?;
    let mut nodes = snapshot
        .delivery_spec
        .graph
        .nodes
        .iter()
        .map(|node| node.id.clone())
        .collect::<Vec<_>>();
    nodes.sort();
    let expected_node_count =
        u32::try_from(nodes.len()).map_err(|_| BridgeError::InvalidStateTransition)?;
    let nodes = nodes
        .into_iter()
        .enumerate()
        .map(|(ordinal, node)| {
            Ok(HistoryNodeReservationV3 {
                node,
                sorted_ordinal: u32::try_from(ordinal)
                    .map_err(|_| BridgeError::InvalidStateTransition)?,
                resource_flight_id: bridge_core::resource_flight::ResourceFlightIdV1::mint()?,
            })
        })
        .collect::<Result<Vec<_>, BridgeError>>()?;
    let structured = AttemptReservationV3 {
        schema_version: WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
        reservation: AttemptReservation {
            identity: snapshot.attempt.clone(),
            task_id: Some(task),
            workflow: snapshot.delivery_spec.graph.id.as_str().to_owned(),
            task_class: "workflow".into(),
            surface: ExecutionSurface::ServedTask,
            policy: "r2f1b".into(),
            workload_fingerprint: snapshot
                .workload_identity()
                .map_err(|_| BridgeError::InvalidStateTransition)?,
            started_ms,
            workload_fingerprint_complete: true,
            prompt_acceptance: "not_dispatched".into(),
            pinned: false,
        },
        controls_json,
        controls_fingerprint: snapshot.delivery_spec.controls_fingerprint.clone(),
        workflow_snapshot_digest: snapshot
            .digest()
            .map_err(|_| BridgeError::InvalidStateTransition)?,
        expected_node_count,
        nodes,
    };
    structured
        .validate()
        .map_err(|_| BridgeError::InvalidStateTransition)?;
    Ok(structured)
}

/// Detached progress sink: persists each event via the sequenced store methods
/// (durable-first), then publishes a `WorkflowProgressFrame` to the task's
/// in-memory `TaskProgressHub`. A durable-write `Err` propagates (aborts the
/// drain) — preserving the W3b "checkpoint-write-failure ⇒ task Failed" contract.
pub struct DetachedProgressSink {
    store: Arc<dyn TaskStore>,
    task: TaskId,
    hub: Arc<TaskProgressHub>,
    terminal_barrier: Option<TerminalSummaryBarrier>,
    cleanup_observation: Option<(WorkflowCleanupDisposition, u64)>,
}

impl DetachedProgressSink {
    pub fn new(store: Arc<dyn TaskStore>, task: TaskId, hub: Arc<TaskProgressHub>) -> Self {
        Self {
            store,
            task,
            hub,
            terminal_barrier: None,
            cleanup_observation: None,
        }
    }

    pub fn with_terminal_barrier(mut self, barrier: Option<TerminalSummaryBarrier>) -> Self {
        self.terminal_barrier = barrier;
        self
    }
    fn operation_id(&self) -> Result<OperationId, BridgeError> {
        OperationId::parse(format!("op-{}", self.task.as_str()))
    }
}

#[async_trait::async_trait]
impl WorkflowSink for DetachedProgressSink {
    // `NodeId::parse` here uses a raw `?`: node names come from the already-validated
    // workflow graph, so this parse is infallible in practice. This sink
    // is only ever driven by the detached runner, which normalizes ANY drain `Err` to a
    // terminal `Failed` — so the parse error's disposition is moot on this path.
    async fn node_started(&mut self, node: &str) -> Result<(), BridgeError> {
        self.node_started_with_selection(node, None).await
    }
    async fn node_started_with_selection(
        &mut self,
        node: &str,
        selection: Option<&bridge_core::domain::EffectiveConfig>,
    ) -> Result<(), BridgeError> {
        let node_id = bridge_core::ids::NodeId::parse(node)?;
        let operation_id = self.operation_id()?;
        let seq = self
            .store
            .record_node_started_with_selection(
                &self.task,
                &node_id,
                &operation_id,
                now_ms(),
                selection,
            )
            .await?;
        self.hub.publish(WorkflowProgressFrame {
            v: 1,
            seq,
            phase: Phase::Live,
            kind: FrameKind::NodeStarted {
                node: node.to_string(),
                selection: selection.cloned(),
            },
        });
        Ok(())
    }

    async fn node_finished(
        &mut self,
        node: &str,
        ok: bool,
        output: &str,
        usage: Option<&bridge_core::orch::UsageSnapshot>,
        terminal_json: Option<&str>,
        policy_trigger_json: Option<&str>,
        policy_trigger_barrier_result: Option<
            &bridge_workflow::fanout::PolicyTriggerBarrierResultV1,
        >,
    ) -> Result<(), BridgeError> {
        if matches!(
            policy_trigger_barrier_result,
            Some(bridge_workflow::fanout::PolicyTriggerBarrierResultV1::PrimaryFailed)
        ) {
            return Err(BridgeError::StoreFailure);
        }
        let node_id = bridge_core::ids::NodeId::parse(node)?;
        let operation_id = self.operation_id()?;
        let seq = match terminal_json {
            Some(terminal_json) => {
                // A candidate's structured NodeCompletion is already durable.
                // V2 exact replay acknowledges it and returns its original seq
                // without another checkpoint or journal completion. Conflicting
                // output/usage/evidence refuses; ordinary nodes still write here.
                self.store
                    .put_node_checkpoint_sequenced_v2(
                        &self.task,
                        &node_id,
                        &operation_id,
                        output,
                        ok,
                        now_ms(),
                        usage,
                        terminal_json,
                        policy_trigger_json,
                    )
                    .await?
            }
            None if policy_trigger_json.is_none() => {
                self.store
                    .put_node_checkpoint_sequenced(
                        &self.task,
                        &node_id,
                        &operation_id,
                        output,
                        ok,
                        now_ms(),
                        usage,
                    )
                    .await?
            }
            None => return Err(BridgeError::StoreFailure),
        };
        if let (Some(terminal_json), Some(barrier)) =
            (terminal_json, self.terminal_barrier.as_ref())
        {
            if let Some(history) = barrier.inner.history.as_ref() {
                let result = history
                    .commit_node_terminal_v2(
                        barrier.attempt_id(),
                        &node_id,
                        terminal_json,
                        policy_trigger_json,
                    )
                    .await;
                let unavailable = match result {
                    Ok(
                        bridge_core::workflow_history::TerminalWrite::Applied
                        | bridge_core::workflow_history::TerminalWrite::Replayed,
                    ) => None,
                    Ok(bridge_core::workflow_history::TerminalWrite::Conflict) => {
                        Some(bridge_core::workflow_history::LedgerUnavailableReason::Collision)
                    }
                    Err(error) => Some(error.reason),
                };
                if let Some(reason) = unavailable {
                    barrier.inner.telemetry.record(reason);
                    barrier.inner.observer().record_workflow(
                        &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason },
                    );
                    let _ = self
                        .store
                        .mark_attempt_telemetry_unavailable(
                            &self.task,
                            barrier.attempt_id(),
                            reason,
                        )
                        .await;
                }
            }
        }
        self.hub.publish(WorkflowProgressFrame {
            v: 1,
            seq,
            phase: Phase::Live,
            kind: FrameKind::NodeFinished {
                node: node.to_string(),
                ok,
                output: output.to_string(),
                usage: usage.cloned(),
                terminal_json: terminal_json.map(str::to_owned),
                policy_trigger_json: policy_trigger_json.map(str::to_owned),
            },
        });
        Ok(())
    }

    async fn cleanup_observed(
        &mut self,
        disposition: WorkflowCleanupDisposition,
        duration_ms: u64,
    ) -> Result<(), BridgeError> {
        if self.cleanup_observation.is_some() {
            return Err(BridgeError::StoreFailure);
        }
        self.cleanup_observation = Some((disposition, duration_ms));
        Ok(())
    }

    async fn terminal(
        &mut self,
        outcome: WorkflowOutcome,
        output: String,
    ) -> Result<(), BridgeError> {
        let workflow_outcome = outcome.durable();
        let (status, result, error) = match &outcome {
            WorkflowOutcome::Completed | WorkflowOutcome::CompletedDegraded => (
                bridge_core::task_store::TaskRecordStatus::Completed,
                Some(output.as_str()),
                None,
            ),
            WorkflowOutcome::Failed => (
                bridge_core::task_store::TaskRecordStatus::Failed,
                None,
                Some(output.as_str()),
            ),
            WorkflowOutcome::Canceled => (
                bridge_core::task_store::TaskRecordStatus::Canceled,
                None,
                None,
            ),
        };
        let (cleanup_disposition, cleanup_ms) = self
            .cleanup_observation
            .map(|(disposition, duration_ms)| (disposition.as_str(), duration_ms))
            .unwrap_or(("unknown", 0));
        let operation_id = self.operation_id()?;
        let commit = commit_terminal_projection(
            &self.store,
            &self.task,
            &operation_id,
            status,
            result,
            error,
            now_ms(),
            workflow_outcome,
            self.terminal_barrier.as_ref(),
            cleanup_disposition,
            cleanup_ms,
        )
        .await?;
        let seq = commit.seq;
        if let Some(reason) = commit.telemetry_unavailable {
            self.hub.publish(WorkflowProgressFrame {
                v: 1,
                seq: seq.saturating_sub(1),
                phase: Phase::Live,
                kind: FrameKind::TelemetryUnavailable { reason },
            });
        }
        self.hub.publish(WorkflowProgressFrame {
            v: 1,
            seq,
            phase: Phase::Live,
            kind: FrameKind::Terminal {
                outcome: match commit.workflow_outcome {
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed => {
                        TerminalOutcome::Completed
                    }
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                        TerminalOutcome::CompletedDegraded
                    }
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                        TerminalOutcome::Canceled
                    }
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed
                    | bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                        TerminalOutcome::Failed
                    }
                },
                output: commit.output,
            },
        });
        Ok(())
    }
}

pub struct DetachedRichSink {
    store: Arc<dyn TaskStore>,
    task: TaskId,
    op: OperationId,
    hub: Arc<TaskProgressHub>,
    queue: std::sync::Mutex<VecDeque<OrchEventKind>>,
}

#[async_trait::async_trait]
impl RichEventSink for DetachedRichSink {
    fn record(&self, kind: OrchEventKind) {
        self.queue.lock().unwrap().push_back(kind);
    }

    async fn flush(&self) -> Result<(), BridgeError> {
        let kinds: Vec<_> = {
            let mut queue = self.queue.lock().unwrap();
            queue.drain(..).collect()
        };
        // Attempt EVERY queued row (do NOT abort on the first error) so one bad row can't drop the
        // rest of a node's liveness; report a failure if ANY row failed (the executor's happy-path
        // barrier maps that to a node failure). Each committed row's seq is strictly < the node's
        // later NodeFinished seq, so committed rows always precede NodeFinished (the ordering keystone).
        let mut first_err: Option<BridgeError> = None;
        for kind in kinds {
            match self
                .store
                .record_event_sequenced(&self.task, &self.op, now_ms(), kind.clone())
                .await
            {
                Ok(seq) => {
                    if let Some(frame) =
                        crate::detached::project_orch_frame(&kind, Phase::Live, seq)
                    {
                        self.hub.publish(frame);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

pub struct DetachedRichSinkFactory {
    pub store: Arc<dyn TaskStore>,
    pub task: TaskId,
    pub op: OperationId,
    pub hub: Arc<TaskProgressHub>,
}

impl RichEventSinkFactory for DetachedRichSinkFactory {
    fn make(&self, _node: &NodeId) -> Arc<dyn RichEventSink> {
        Arc::new(DetachedRichSink {
            store: self.store.clone(),
            task: self.task.clone(),
            op: self.op.clone(),
            hub: self.hub.clone(),
            queue: std::sync::Mutex::new(VecDeque::new()),
        })
    }
}

struct DetachedCompositeRichSink {
    durable: Arc<dyn RichEventSink>,
    attempt: Arc<dyn RichEventSink>,
}

#[async_trait::async_trait]
impl RichEventSink for DetachedCompositeRichSink {
    fn record(&self, kind: OrchEventKind) {
        self.durable.record(kind.clone());
        self.attempt.record(kind);
    }

    async fn flush(&self) -> Result<(), BridgeError> {
        let durable = self.durable.flush().await;
        let attempt = self.attempt.flush().await;
        durable.and(attempt)
    }

    fn attempt_recorder(&self) -> Option<Arc<dyn bridge_core::attempt_activity::AttemptRecorder>> {
        self.attempt
            .attempt_recorder()
            .or_else(|| self.durable.attempt_recorder())
    }

    fn terminal_evidence_for_turn(
        &self,
        capability: bridge_core::terminal_evidence::EvidenceCapability,
        generation: u64,
        session_id: &str,
        turn_id: &str,
    ) -> Result<Option<Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink>>, BridgeError>
    {
        if let Some(sink) = self
            .attempt
            .terminal_evidence_for_turn(capability, generation, session_id, turn_id)?
        {
            return Ok(Some(sink));
        }
        self.durable
            .terminal_evidence_for_turn(capability, generation, session_id, turn_id)
    }
}

struct DetachedCompositeRichSinkFactory {
    durable: Arc<dyn RichEventSinkFactory>,
    attempt: Arc<dyn RichEventSinkFactory>,
}

impl RichEventSinkFactory for DetachedCompositeRichSinkFactory {
    fn make(&self, node: &NodeId) -> Arc<dyn RichEventSink> {
        Arc::new(DetachedCompositeRichSink {
            durable: self.durable.make(node),
            attempt: self.attempt.make(node),
        })
    }

    fn monotonic_clock(&self) -> Option<Arc<dyn bridge_core::attempt_activity::MonotonicClock>> {
        self.attempt
            .monotonic_clock()
            .or_else(|| self.durable.monotonic_clock())
    }
}
/// Drop guard: if the runner exits without finalizing (early return, error, or
/// **panic**), finalize `Failed` (via `finalize_detached`) and remove the cancel token.
/// `finalize_detached` writes the terminal through the SEQUENCED path (so `terminal_seq`
/// is never NULL), broadcasts a `Terminal{Failed}` frame to the task's hub, and removes
/// the hub from `progress_hubs` (the hub never leaks on panic). Within a serve lifetime a
/// `Working` row is then orphaned only if the sequenced write itself fails (the named §8
/// gap); the boot sweep is the cross-restart backstop.
pub struct Finalizer {
    pub store: Arc<dyn TaskStore>,
    pub task: TaskId,
    pub cancels: Arc<Mutex<std::collections::HashMap<TaskId, CancellationToken>>>,
    pub progress_hubs: Arc<Mutex<std::collections::HashMap<TaskId, Arc<TaskProgressHub>>>>,
    pub hub: Arc<TaskProgressHub>,
    pub terminal_barrier: Option<TerminalSummaryBarrier>,
    pub done: bool,
}

impl Drop for Finalizer {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let store = self.store.clone();
        let task = self.task.clone();
        let cancels = self.cancels.clone();
        let progress_hubs = self.progress_hubs.clone();
        let hub = self.hub.clone();
        let terminal_barrier = self.terminal_barrier.clone();
        tokio::spawn(async move {
            // Reuse the shared detached-finalize path: sequenced terminal + Terminal frame
            // broadcast + hub removal (so the panic path matches every other terminal).
            let _ = finalize_detached_with_barrier(
                &store,
                &progress_hubs,
                &task,
                TaskRecordStatus::Failed,
                None,
                Some("runner ended without terminal"),
                Some(&hub),
                terminal_barrier.as_ref(),
                "unknown",
            )
            .await;
            cancels.lock().await.remove(&task);
        });
    }
}

#[cfg(test)]
mod sink_tests {
    use super::*;
    use bridge_core::workflow_history::WorkflowHistoryStore;

    /// Sink whose `terminal` always returns an error — used to verify that
    /// `drain_workflow` aborts and propagates the error.
    struct FailTerminalSink;

    #[async_trait::async_trait]
    impl WorkflowSink for FailTerminalSink {
        async fn terminal(&mut self, _o: WorkflowOutcome, _out: String) -> Result<(), BridgeError> {
            Err(BridgeError::StoreFailure)
        }
    }

    #[tokio::test]
    async fn drain_aborts_on_sink_error() {
        let stream: WorkflowStream =
            Box::pin(futures::stream::iter(vec![Ok(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output: "x".into(),
            })]));
        let mut sink = FailTerminalSink;
        assert!(drain_workflow(stream, &mut sink).await.is_err());
    }

    #[test]
    fn measured_terminal_partitions_queue_and_cleanup_out_of_work() {
        let terminal = measured_workflow_terminal(
            std::time::Instant::now() - std::time::Duration::from_millis(100),
            u64::MAX,
            1_000,
            "completed",
            bridge_core::workflow_history::NodeCounts::default(),
            true,
            30,
            20,
            "failed",
        );

        assert_eq!(terminal.queue_ms, 30);
        assert_eq!(terminal.cleanup_ms, 20);
        assert_eq!(terminal.cleanup_disposition, "failed");
        assert!(
            terminal.work_ms <= terminal.end_to_end_ms.saturating_sub(50),
            "queue and cleanup must never be charged to work: {terminal:?}"
        );
        assert_eq!(
            terminal.queue_ms + terminal.work_ms + terminal.cleanup_ms + terminal.finalization_ms,
            terminal.end_to_end_ms
        );
        assert_eq!(
            terminal
                .phase_durations
                .iter()
                .map(|phase| phase.duration_ms)
                .sum::<u64>(),
            terminal.end_to_end_ms
        );

        let no_wait = measured_workflow_terminal(
            std::time::Instant::now() - std::time::Duration::from_millis(20),
            u64::MAX,
            1_001,
            "completed",
            bridge_core::workflow_history::NodeCounts::default(),
            true,
            0,
            0,
            "not_needed",
        );
        assert_eq!(no_wait.queue_ms, 0);
        assert_eq!(no_wait.cleanup_ms, 0);
        assert_eq!(
            no_wait.work_ms + no_wait.finalization_ms,
            no_wait.end_to_end_ms
        );
    }
    #[test]
    fn served_terminal_barrier_projects_its_production_rich_sink_evidence() {
        struct TestObserver;
        impl bridge_core::ports::Observer for TestObserver {
            fn record(&self, _: &bridge_core::ports::ObsEvent<'_>) {}
        }

        use bridge_core::terminal_evidence::{
            EvidenceAcceptance, EvidenceCapability, FinalPresence, ProducerTerminal,
            TurnEvidenceEnvelope, TURN_EVIDENCE_VERSION,
        };

        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        let store: Arc<dyn TaskStore> = Arc::new(bridge_core::task_store::MemoryTaskStore::new());
        let barrier = workflow_terminal_summary_barrier(
            None,
            AttemptTelemetryState::default(),
            store,
            task,
            identity,
            Arc::new(TestObserver),
            "served-evidence".into(),
            std::time::Instant::now(),
            0,
        );
        assert!(Arc::ptr_eq(
            &barrier.inner.clock,
            &barrier.inner.attempt_telemetry.clock(),
        ));
        let attempt = barrier.rich_sink_factory();
        let production = DetachedCompositeRichSinkFactory {
            durable: attempt.clone(),
            attempt,
        };
        assert!(Arc::ptr_eq(
            &barrier.inner.clock,
            &production.monotonic_clock().unwrap(),
        ));
        let rich = production.make(&bridge_core::ids::NodeId::parse("only").unwrap());
        let sink = rich
            .terminal_evidence_for_turn(EvidenceCapability::V1, 1, "bridge-session", "bridge-turn")
            .unwrap()
            .unwrap();
        let binding = sink.binding().unwrap();
        assert_eq!(
            sink.accept(TurnEvidenceEnvelope {
                version: TURN_EVIDENCE_VERSION.into(),
                generation: binding.generation,
                session_id: binding.session_id,
                turn_id: binding.turn_id,
                attempt_id: binding.attempt_id,
                marker_nonce: binding.marker_nonce,
                native_turn_id: "native-turn".into(),
                sequence: 1,
                producer: ProducerTerminal::Completed,
                final_presence: FinalPresence::Nonempty,
                ordered_notifications_drained: true,
                complete: true,
            }),
            EvidenceAcceptance::Accepted,
        );
        sink.record_deliverable_final();
        sink.close();

        let mut terminal = measured_workflow_terminal(
            std::time::Instant::now(),
            0,
            1,
            "completed",
            bridge_core::workflow_history::NodeCounts::default(),
            true,
            0,
            0,
            "complete",
        );
        apply_workflow_terminal_evidence(
            &mut terminal,
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed,
            barrier.inner.attempt_telemetry.evidence().as_ref(),
        );
        assert_eq!(terminal.outcome, "completed");
        assert_eq!(terminal.terminal_reason, "completed_final");
        assert_eq!(terminal.terminal_evidence_capability, "v1");
        assert!(terminal.terminal_evidence_complete);
    }

    #[tokio::test]
    async fn served_projection_publishes_evidence_resolved_delivery_conflict() {
        struct TestObserver;
        impl bridge_core::ports::Observer for TestObserver {
            fn record(&self, _: &bridge_core::ports::ObsEvent<'_>) {}
        }

        use bridge_core::terminal_evidence::{
            EvidenceAcceptance, EvidenceCapability, FinalPresence, ProducerTerminal,
            TurnEvidenceEnvelope, TURN_EVIDENCE_VERSION,
        };

        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        let concrete_store = Arc::new(bridge_core::task_store::MemoryTaskStore::new());
        concrete_store
            .create_with_attempt_locator(
                &make_task_record(task.as_str()),
                &bridge_core::task_store::TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        let store: Arc<dyn TaskStore> = concrete_store.clone();
        let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
        history
            .reserve(&bridge_core::workflow_history::AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: "served-evidence".into(),
                task_class: "workflow".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                policy: "r2f0b".into(),
                workload_fingerprint: "delivery-conflict".into(),
                started_ms: 1,
                workload_fingerprint_complete: true,
                prompt_acceptance: "dispatch_uncertain".into(),
                pinned: false,
            })
            .await
            .unwrap();
        let barrier = workflow_terminal_summary_barrier(
            Some(history.clone()),
            AttemptTelemetryState::default(),
            store.clone(),
            task.clone(),
            identity.clone(),
            Arc::new(TestObserver),
            "served-evidence".into(),
            std::time::Instant::now(),
            0,
        );
        let rich = barrier
            .rich_sink_factory()
            .make(&bridge_core::ids::NodeId::parse("only").unwrap());
        let sink = rich
            .terminal_evidence_for_turn(EvidenceCapability::V1, 1, "bridge-session", "bridge-turn")
            .unwrap()
            .unwrap();
        let binding = sink.binding().unwrap();
        assert_eq!(
            sink.accept(TurnEvidenceEnvelope {
                version: TURN_EVIDENCE_VERSION.into(),
                generation: binding.generation,
                session_id: binding.session_id,
                turn_id: binding.turn_id,
                attempt_id: binding.attempt_id,
                marker_nonce: binding.marker_nonce,
                native_turn_id: "native-turn".into(),
                sequence: 1,
                producer: ProducerTerminal::Completed,
                final_presence: FinalPresence::Nonempty,
                ordered_notifications_drained: true,
                complete: true,
            }),
            EvidenceAcceptance::Accepted,
        );
        sink.close();

        let hubs = Arc::new(Mutex::new(HashMap::new()));
        finalize_detached_with_barrier(
            &store,
            &hubs,
            &task,
            TaskRecordStatus::Completed,
            Some("ran_out_of_turns"),
            None,
            None,
            Some(&barrier),
            "complete",
        )
        .await
        .unwrap();

        let task_row = concrete_store.get(&task).await.unwrap().unwrap();
        assert_eq!(task_row.status, TaskRecordStatus::Failed);
        assert_eq!(
            task_row.error.as_deref(),
            Some("protocol_final_delivery_conflict")
        );
        let terminal = history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .unwrap();
        assert_eq!(terminal.outcome, "failed");
        assert_eq!(terminal.terminal_reason, "protocol_final_delivery_conflict");
    }

    struct FailFirstNodeSink {
        calls: usize,
    }

    #[async_trait::async_trait]
    impl WorkflowSink for FailFirstNodeSink {
        async fn node_finished(
            &mut self,
            _node: &str,
            _ok: bool,
            _output: &str,
            _usage: Option<&bridge_core::orch::UsageSnapshot>,
            _terminal_json: Option<&str>,
            _policy_trigger_json: Option<&str>,
            _policy_trigger_barrier_result: Option<
                &bridge_workflow::fanout::PolicyTriggerBarrierResultV1,
            >,
        ) -> Result<(), BridgeError> {
            self.calls += 1;
            Err(BridgeError::StoreFailure)
        }

        async fn terminal(
            &mut self,
            _outcome: WorkflowOutcome,
            _output: String,
        ) -> Result<(), BridgeError> {
            panic!("no sink calls are allowed after the first durable error")
        }
    }

    #[tokio::test]
    async fn detached_sink_error_cancels_and_drains_sibling_flush_before_returning() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cancel = CancellationToken::new();
        let sibling_cancel = cancel.clone();
        let rich_flushes = Arc::new(AtomicUsize::new(0));
        let sibling_flushes = rich_flushes.clone();
        let node = NodeId::parse("checkpoint-owner").unwrap();
        let first = futures::stream::once(async move {
            Ok(WorkflowEvent::NodeFinished {
                node,
                ok: true,
                output: "checkpoint".into(),
                usage: None,
                terminal_json: None,
                policy_trigger_json: None,
                policy_trigger_barrier_result: None,
            })
        });
        let sibling = futures::stream::once(async move {
            sibling_cancel.cancelled().await;
            sibling_flushes.fetch_add(1, Ordering::SeqCst);
            Ok(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Canceled,
                output: "canceled after sibling flush".into(),
            })
        });
        let stream: WorkflowStream = Box::pin(first.chain(sibling));
        let mut sink = FailFirstNodeSink { calls: 0 };

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            drain_workflow_cancel_on_sink_error(stream, &mut sink, cancel.clone()),
        )
        .await
        .expect("cancel-and-drain must not park")
        .expect_err("the first checkpoint error remains primary");

        assert!(matches!(error, BridgeError::StoreFailure));
        assert!(cancel.is_cancelled());
        assert_eq!(sink.calls, 1);
        assert_eq!(rich_flushes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn primary_failed_policy_barrier_is_never_retried_by_detached_sink() {
        use bridge_core::execution_policy::{
            ControlEventIdV1, FanOutPolicyNameV1, NodeCleanupDispositionV1, NodeCleanupV1,
            NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
        };
        use bridge_core::ids::AttemptId;

        let concrete = Arc::new(bridge_core::task_store::MemoryTaskStore::new());
        let store: Arc<dyn TaskStore> = concrete.clone();
        let task = TaskId::parse("primary-failed-no-retry").unwrap();
        store
            .create(&make_task_record(task.as_str()))
            .await
            .unwrap();
        let hub = Arc::new(TaskProgressHub::new());
        let mut sink = DetachedProgressSink::new(store, task.clone(), hub);
        sink.node_started("selected").await.unwrap();

        let attempt = AttemptId::parse("attempt-44444444444444444444444444444444").unwrap();
        let trigger = PolicyTriggerV1 {
            schema_version: 1,
            id: ControlEventIdV1::for_attempt(&attempt, 0),
            node: PolicyNodeRefV1::from_node_id(0, "selected"),
            policy: FanOutPolicyNameV1::FailFast,
            grace_ms: None,
        };
        let trigger_json = String::from_utf8(trigger.encode_canonical().unwrap()).unwrap();
        let terminal = NodeTerminalV1 {
            schema_version: 1,
            primary: NodePrimaryDispositionV1::Failed,
            cleanup: NodeCleanupV1 {
                disposition: NodeCleanupDispositionV1::Complete,
                duration_ms: 1,
            },
            cause: None,
            prompt_may_have_been_accepted: false,
            degraded_ancestry: false,
            policy_trigger_id: Some(trigger.id),
        };
        let terminal_json = String::from_utf8(terminal.encode_canonical().unwrap()).unwrap();

        let error = sink
            .node_finished(
                "selected",
                false,
                "FAILED",
                None,
                Some(&terminal_json),
                Some(&trigger_json),
                Some(&bridge_workflow::fanout::PolicyTriggerBarrierResultV1::PrimaryFailed),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, BridgeError::StoreFailure));
        let snapshot = concrete.progress_snapshot(&task).await.unwrap();
        assert!(snapshot.checkpoints.is_empty());
        assert_eq!(
            snapshot.starts.len(),
            1,
            "the uncommitted start remains recoverable"
        );
        assert!(concrete
            .node_terminal_evidence(&task)
            .await
            .unwrap()
            .is_empty());
        assert!(concrete
            .workflow_task_evidence(&task)
            .await
            .unwrap()
            .policy_trigger_json
            .is_none());
        let journal = concrete.journal_from(&task, -1).await.unwrap();
        assert_eq!(journal.len(), 1);
        assert!(matches!(
            journal[0].kind,
            bridge_core::orch::OrchEventKind::NodeStarted { .. }
        ));
    }

    /// Recording sink that logs the order of calls. Used to assert that
    /// `drain_workflow` fully awaits `node_finished` before delivering the next
    /// event (the sequential `while let … stream.next().await` loop guarantees
    /// this; the test makes it explicit and observable).
    struct RecordingSink {
        log: Vec<&'static str>,
    }

    #[async_trait::async_trait]
    impl WorkflowSink for RecordingSink {
        async fn node_started(&mut self, _node: &str) -> Result<(), BridgeError> {
            self.log.push("node_started");
            Ok(())
        }
        async fn node_finished(
            &mut self,
            _node: &str,
            _ok: bool,
            _output: &str,
            _usage: Option<&bridge_core::orch::UsageSnapshot>,
            _terminal_json: Option<&str>,
            _policy_trigger_json: Option<&str>,
            _policy_trigger_barrier_result: Option<
                &bridge_workflow::fanout::PolicyTriggerBarrierResultV1,
            >,
        ) -> Result<(), BridgeError> {
            self.log.push("node_finished");
            Ok(())
        }
        async fn terminal(&mut self, _o: WorkflowOutcome, _out: String) -> Result<(), BridgeError> {
            self.log.push("terminal");
            Ok(())
        }
    }

    /// Proves that `drain_workflow` awaits `node_finished("a", …)` before
    /// delivering the next stream event (NodeStarted "b") to the sink.
    /// The hand-built stream emulates a 2-node (a → b) pipeline ordering:
    ///   NodeStarted(a) → NodeFinished(a) → NodeStarted(b) → NodeFinished(b) → Terminal
    /// The sink records every call in order; after drain we assert the exact
    /// sequence, which can only be correct if each `node_finished` is awaited
    /// before the loop advances to the next stream item.
    #[tokio::test]
    async fn drain_awaits_node_finished_before_next() {
        use bridge_core::ids::NodeId;
        let a = NodeId::parse("a").unwrap();
        let b = NodeId::parse("b").unwrap();
        let events = vec![
            Ok(WorkflowEvent::NodeStarted {
                node: a.clone(),
                selection: None,
            }),
            Ok(WorkflowEvent::NodeFinished {
                node: a.clone(),
                ok: true,
                output: "out-a".into(),
                usage: None,
                terminal_json: None,
                policy_trigger_json: None,
                policy_trigger_barrier_result: None,
            }),
            Ok(WorkflowEvent::NodeStarted {
                node: b.clone(),
                selection: None,
            }),
            Ok(WorkflowEvent::NodeFinished {
                node: b.clone(),
                ok: true,
                output: "out-b".into(),
                usage: None,
                terminal_json: None,
                policy_trigger_json: None,
                policy_trigger_barrier_result: None,
            }),
            Ok(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output: "done".into(),
            }),
        ];
        let stream: WorkflowStream = Box::pin(futures::stream::iter(events));
        let mut sink = RecordingSink { log: Vec::new() };
        let result = drain_workflow(stream, &mut sink).await;
        assert!(result.is_ok());
        assert!(result.unwrap(), "terminal_seen should be true");
        // node_finished("a") must appear before node_started("b") in the log.
        assert_eq!(
            sink.log,
            vec![
                "node_started",
                "node_finished",
                "node_started",
                "node_finished",
                "terminal"
            ],
            "drain must fully await each sink call before advancing to the next event"
        );
    }

    // ── DetachedProgressSink tests ────────────────────────────────────────────

    /// Helper: build a minimal Working `TaskRecord` for use in store tests.
    fn make_task_record(id: &str) -> bridge_core::task_store::TaskRecord {
        bridge_core::task_store::TaskRecord {
            id: TaskId::parse(id).unwrap(),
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
            session_cwd: None,
            batch_id: None,
            item_id: None,
            artifacts_purged_at: None,
        }
    }

    #[derive(Clone, Copy)]
    enum TerminalHistoryMode {
        Applied,
        Conflict,
        Error,
    }

    struct TerminalFaultHistory {
        inner: bridge_core::workflow_history::MemoryWorkflowHistoryStore,
        mode: TerminalHistoryMode,
        terminal_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl bridge_core::workflow_history::WorkflowHistoryStore for TerminalFaultHistory {
        async fn reserve(
            &self,
            row: &bridge_core::workflow_history::AttemptReservation,
        ) -> Result<(), bridge_core::workflow_history::LedgerError> {
            self.inner.reserve(row).await
        }

        async fn mark_prompt_acceptance(
            &self,
            id: &bridge_core::ids::AttemptId,
            acceptance: &str,
        ) -> Result<(), bridge_core::workflow_history::LedgerError> {
            self.inner.mark_prompt_acceptance(id, acceptance).await
        }

        async fn terminalize(
            &self,
            id: &bridge_core::ids::AttemptId,
            terminal: &bridge_core::workflow_history::AttemptTerminal,
        ) -> Result<
            bridge_core::workflow_history::TerminalWrite,
            bridge_core::workflow_history::LedgerError,
        > {
            self.terminal_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.mode {
                TerminalHistoryMode::Applied => self.inner.terminalize(id, terminal).await,
                TerminalHistoryMode::Conflict => {
                    Ok(bridge_core::workflow_history::TerminalWrite::Conflict)
                }
                TerminalHistoryMode::Error => Err(bridge_core::workflow_history::LedgerError::new(
                    bridge_core::workflow_history::LedgerUnavailableReason::Io,
                )),
            }
        }

        async fn set_pinned(
            &self,
            id: &bridge_core::ids::AttemptId,
            pinned: bool,
        ) -> Result<bool, bridge_core::workflow_history::LedgerError> {
            self.inner.set_pinned(id, pinned).await
        }

        async fn interrupt_active(
            &self,
            completed_ms: i64,
        ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
            self.inner.interrupt_active(completed_ms).await
        }

        async fn latest_reservation_for_task(
            &self,
            task: &TaskId,
        ) -> Result<
            Option<bridge_core::workflow_history::AttemptReservation>,
            bridge_core::workflow_history::LedgerError,
        > {
            self.inner.latest_reservation_for_task(task).await
        }

        async fn completed_between(
            &self,
            start_ms: i64,
            end_ms: i64,
        ) -> Result<
            Vec<bridge_core::workflow_history::CompletedAttempt>,
            bridge_core::workflow_history::LedgerError,
        > {
            self.inner.completed_between(start_ms, end_ms).await
        }
    }

    #[derive(Default)]
    struct WorkflowCompletionCounts {
        started: std::sync::atomic::AtomicUsize,
        finished: std::sync::atomic::AtomicUsize,
        stopped: std::sync::atomic::AtomicUsize,
        telemetry: std::sync::atomic::AtomicUsize,
        in_flight: std::sync::atomic::AtomicIsize,
    }

    impl bridge_core::ports::Observer for WorkflowCompletionCounts {
        fn record(&self, _event: &bridge_core::ports::ObsEvent<'_>) {}

        fn record_workflow(&self, event: &bridge_core::ports::WorkflowObsEvent<'_>) {
            use std::sync::atomic::Ordering;
            match event {
                bridge_core::ports::WorkflowObsEvent::Started { .. } => {
                    self.started.fetch_add(1, Ordering::SeqCst);
                    self.in_flight.fetch_add(1, Ordering::SeqCst);
                }
                bridge_core::ports::WorkflowObsEvent::Finished { .. } => {
                    self.finished.fetch_add(1, Ordering::SeqCst);
                    assert!(self.in_flight.fetch_sub(1, Ordering::SeqCst) > 0);
                }
                bridge_core::ports::WorkflowObsEvent::Stopped { .. } => {
                    self.stopped.fetch_add(1, Ordering::SeqCst);
                    assert!(self.in_flight.fetch_sub(1, Ordering::SeqCst) > 0);
                }
                bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { .. } => {
                    self.telemetry.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    }

    impl WorkflowCompletionCounts {
        fn values(&self) -> (usize, usize, usize, usize, isize) {
            use std::sync::atomic::Ordering;
            (
                self.started.load(Ordering::SeqCst),
                self.finished.load(Ordering::SeqCst),
                self.stopped.load(Ordering::SeqCst),
                self.telemetry.load(Ordering::SeqCst),
                self.in_flight.load(Ordering::SeqCst),
            )
        }
    }

    #[tokio::test]
    async fn production_terminal_projection_balances_every_settlement_path_exactly_once() {
        struct Case {
            name: &'static str,
            status: TaskRecordStatus,
            history: TerminalHistoryMode,
            fail_primary: bool,
            fail_marker: bool,
            fail_projection_ready: bool,
            succeeds: bool,
            finishes: bool,
            telemetry_events: usize,
            terminal_calls: usize,
        }

        let cases = [
            Case {
                name: "normal_success",
                status: TaskRecordStatus::Completed,
                history: TerminalHistoryMode::Applied,
                fail_primary: false,
                fail_marker: false,
                fail_projection_ready: false,
                succeeds: true,
                finishes: true,
                telemetry_events: 0,
                terminal_calls: 1,
            },
            Case {
                name: "cancellation",
                status: TaskRecordStatus::Canceled,
                history: TerminalHistoryMode::Applied,
                fail_primary: false,
                fail_marker: false,
                fail_projection_ready: false,
                succeeds: true,
                finishes: true,
                telemetry_events: 0,
                terminal_calls: 1,
            },
            Case {
                name: "summary_conflict_marker_fallback",
                status: TaskRecordStatus::Failed,
                history: TerminalHistoryMode::Conflict,
                fail_primary: false,
                fail_marker: false,
                fail_projection_ready: false,
                succeeds: true,
                finishes: false,
                telemetry_events: 1,
                terminal_calls: 1,
            },
            Case {
                name: "summary_error_marker_fallback",
                status: TaskRecordStatus::Failed,
                history: TerminalHistoryMode::Error,
                fail_primary: false,
                fail_marker: false,
                fail_projection_ready: false,
                succeeds: true,
                finishes: false,
                telemetry_events: 1,
                terminal_calls: 1,
            },
            Case {
                name: "marker_persistence_error",
                status: TaskRecordStatus::Failed,
                history: TerminalHistoryMode::Error,
                fail_primary: false,
                fail_marker: true,
                fail_projection_ready: false,
                succeeds: false,
                finishes: false,
                telemetry_events: 1,
                terminal_calls: 1,
            },
            Case {
                name: "projection_persistence_error",
                status: TaskRecordStatus::Failed,
                history: TerminalHistoryMode::Applied,
                fail_primary: false,
                fail_marker: false,
                fail_projection_ready: true,
                succeeds: false,
                finishes: true,
                telemetry_events: 0,
                terminal_calls: 1,
            },
            Case {
                name: "primary_finalization_failure",
                status: TaskRecordStatus::Failed,
                history: TerminalHistoryMode::Applied,
                fail_primary: true,
                fail_marker: false,
                fail_projection_ready: false,
                succeeds: false,
                finishes: false,
                telemetry_events: 0,
                terminal_calls: 0,
            },
        ];

        for case in cases {
            let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
            let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
            let concrete_store = Arc::new(super::resume_tests::SelectiveFailureStore {
                inner: bridge_core::task_store::MemoryTaskStore::new(),
                fail_checkpoint: false,
                fail_diagnostic: false,
                fail_primary_terminal: case.fail_primary,
                fail_marker: case.fail_marker,
                fail_projection_ready: case.fail_projection_ready,
            });
            let store: Arc<dyn TaskStore> = concrete_store.clone();
            store
                .create_with_attempt_locator(
                    &make_task_record(task.as_str()),
                    &bridge_core::task_store::TaskAttemptLocator {
                        identity: identity.clone(),
                        telemetry_unavailable: None,
                    },
                )
                .await
                .unwrap();
            let history = Arc::new(TerminalFaultHistory {
                inner: bridge_core::workflow_history::MemoryWorkflowHistoryStore::new(),
                mode: case.history,
                terminal_calls: std::sync::atomic::AtomicUsize::new(0),
            });
            history
                .reserve(&bridge_core::workflow_history::AttemptReservation {
                    identity: identity.clone(),
                    task_id: Some(task.clone()),
                    workflow: "code-review".into(),
                    task_class: "workflow".into(),
                    surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                    policy: "r2f0a".into(),
                    workload_fingerprint: "shape-accounting".into(),
                    started_ms: 1,
                    workload_fingerprint_complete: true,
                    prompt_acceptance: "not_dispatched".into(),
                    pinned: false,
                })
                .await
                .unwrap();
            let observer = Arc::new(WorkflowCompletionCounts::default());
            let barrier = workflow_terminal_summary_barrier(
                Some(history.clone()),
                AttemptTelemetryState::default(),
                store.clone(),
                task.clone(),
                identity,
                observer.clone(),
                case.name.to_owned(),
                std::time::Instant::now(),
                0,
            );
            let duplicate_owner = barrier.clone();
            let hubs = Arc::new(Mutex::new(HashMap::new()));
            let result = finalize_detached_with_barrier(
                &store,
                &hubs,
                &task,
                case.status,
                (case.status == TaskRecordStatus::Completed).then_some("done"),
                (case.status == TaskRecordStatus::Failed).then_some("failed"),
                None,
                Some(&barrier),
                "complete",
            )
            .await;
            assert_eq!(result.is_ok(), case.succeeds, "{}", case.name);
            assert_eq!(
                history
                    .terminal_calls
                    .load(std::sync::atomic::Ordering::SeqCst),
                case.terminal_calls,
                "{}",
                case.name
            );

            if case.fail_primary {
                assert_eq!(observer.values(), (1, 0, 0, 0, 1), "{}", case.name);
            }
            drop(barrier);
            drop(duplicate_owner);
            assert_eq!(
                observer.values(),
                (
                    1,
                    usize::from(case.finishes),
                    usize::from(!case.finishes),
                    case.telemetry_events,
                    0,
                ),
                "{}",
                case.name
            );

            let public_task_row = store.get(&task).await.unwrap().unwrap();
            let pending_projection = store.pending_terminal_projection(&task).await.unwrap();
            let projection_pending = case.fail_marker || case.fail_projection_ready;
            assert_eq!(
                pending_projection.is_some(),
                projection_pending,
                "{}",
                case.name
            );
            let primary_task_row = pending_projection
                .as_ref()
                .map(|pending| &pending.task)
                .unwrap_or(&public_task_row);
            assert_eq!(
                primary_task_row.status,
                if case.fail_primary {
                    TaskRecordStatus::Working
                } else {
                    case.status
                },
                "{}",
                case.name
            );
            if projection_pending {
                assert_eq!(
                    public_task_row.status,
                    TaskRecordStatus::Working,
                    "{}: a pending projection must remain hidden from public reads",
                    case.name
                );
            }
        }
    }

    /// `DetachedProgressSink` persists durable events via the sequenced store
    /// methods AND publishes frames to the hub. Verifies:
    ///   - subscriber receives [NodeStarted, NodeFinished, Terminal] in order
    ///   - seqs are strictly monotonic
    ///   - the store snapshot has a checkpoint with a seq and a `terminal_seq`
    #[tokio::test]
    async fn detached_progress_sink_persists_and_publishes() {
        use crate::detached::{FrameKind, TaskProgressHub};
        use bridge_core::ids::NodeId;
        use bridge_core::task_store::{MemoryTaskStore, TaskStore};

        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let task_id = TaskId::parse("t-prog").unwrap();
        store.create(&make_task_record("t-prog")).await.unwrap();

        let hub = Arc::new(TaskProgressHub::new());
        // Subscribe BEFORE draining so we don't miss frames.
        let mut rx = hub.subscribe();

        let mut sink = DetachedProgressSink::new(store.clone(), task_id.clone(), hub);

        let a = NodeId::parse("a").unwrap();
        let events = vec![
            Ok(WorkflowEvent::NodeStarted {
                node: a.clone(),
                selection: None,
            }),
            Ok(WorkflowEvent::NodeFinished {
                node: a.clone(),
                ok: true,
                output: "out-a".into(),
                usage: None,
                terminal_json: None,
                policy_trigger_json: None,
                policy_trigger_barrier_result: None,
            }),
            Ok(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output: "done".into(),
            }),
        ];
        let stream: WorkflowStream = Box::pin(futures::stream::iter(events));
        let terminal_seen = drain_workflow(stream, &mut sink).await.unwrap();
        assert!(terminal_seen, "terminal_seen must be true");

        // Assert durable state: checkpoint with seq + terminal_seq.
        let snap = store.progress_snapshot(&task_id).await.unwrap();
        assert_eq!(snap.checkpoints.len(), 1, "one checkpoint for node 'a'");
        let (_node, _output, ok, chk_seq) = &snap.checkpoints[0];
        assert!(*ok);
        assert!(*chk_seq > 0, "checkpoint must have a positive seq");
        assert!(snap.terminal_seq.is_some(), "terminal_seq must be set");
        let term_seq = snap.terminal_seq.unwrap();
        assert!(term_seq > *chk_seq, "terminal seq must be > checkpoint seq");

        // Collect published frames from the hub.
        let mut frames = Vec::new();
        while let Ok(f) = rx.try_recv() {
            frames.push(f);
        }
        assert_eq!(
            frames.len(),
            3,
            "expected NodeStarted, NodeFinished, Terminal frames"
        );

        // Verify frame kinds in order.
        assert!(
            matches!(frames[0].kind, FrameKind::NodeStarted { .. }),
            "frame[0] must be NodeStarted"
        );
        assert!(
            matches!(frames[1].kind, FrameKind::NodeFinished { .. }),
            "frame[1] must be NodeFinished"
        );
        assert!(
            matches!(frames[2].kind, FrameKind::Terminal { .. }),
            "frame[2] must be Terminal"
        );

        // Verify strictly monotonic seqs.
        assert!(
            frames[1].seq > frames[0].seq,
            "seqs must be strictly monotonic"
        );
        assert!(
            frames[2].seq > frames[1].seq,
            "seqs must be strictly monotonic"
        );

        // The terminal frame's seq must match the stored terminal_seq (durable-first).
        assert_eq!(
            frames[2].seq, term_seq,
            "terminal frame seq == stored terminal_seq"
        );

        // All frames are Live phase.
        assert!(matches!(frames[0].phase, crate::detached::Phase::Live));
        assert!(matches!(frames[1].phase, crate::detached::Phase::Live));
        assert!(matches!(frames[2].phase, crate::detached::Phase::Live));
    }

    #[tokio::test]
    async fn durable_marker_releases_hidden_terminal_projection() {
        use bridge_core::task_store::{MemoryTaskStore, TaskAttemptLocator, TaskStore};

        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        store
            .create_with_attempt_locator(
                &make_task_record(task.as_str()),
                &TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        let hub = Arc::new(TaskProgressHub::new());
        let mut receiver = hub.subscribe();
        let observer = Arc::new(WorkflowCompletionCounts::default());
        let barrier = workflow_terminal_summary_barrier(
            None,
            AttemptTelemetryState::default(),
            store.clone(),
            task.clone(),
            identity,
            observer.clone(),
            "code-review".into(),
            std::time::Instant::now(),
            0,
        );
        let mut sink = DetachedProgressSink::new(store.clone(), task.clone(), hub)
            .with_terminal_barrier(Some(barrier));
        let stream: WorkflowStream = Box::pin(futures::stream::iter(vec![
            Ok(WorkflowEvent::CleanupObserved {
                disposition: WorkflowCleanupDisposition::Complete,
                duration_ms: 17,
            }),
            Ok(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output: "done".into(),
            }),
        ]));

        assert!(drain_workflow(stream, &mut sink).await.unwrap());
        assert!(store
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            store.get(&task).await.unwrap().unwrap().status,
            TaskRecordStatus::Completed
        );
        let mut frames = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            frames.push(frame);
        }
        assert_eq!(frames.len(), 2);
        assert!(matches!(
            frames[0].kind,
            FrameKind::TelemetryUnavailable {
                reason: bridge_core::workflow_history::LedgerUnavailableReason::Open
            }
        ));
        assert!(matches!(frames[1].kind, FrameKind::Terminal { .. }));
        assert_eq!(
            frames[0].seq + 1,
            frames[1].seq,
            "marker sequence N must precede terminal sequence N+1"
        );
        assert_eq!(observer.values(), (1, 0, 1, 1, 0));
    }

    #[tokio::test]
    async fn boot_reconciler_replays_exact_pending_terminal_before_publication() {
        use bridge_core::task_store::{MemoryTaskStore, TaskAttemptLocator, TaskStore};
        use bridge_core::workflow_history::{
            AttemptReservation, AttemptTerminal, ExecutionSurface, MemoryWorkflowHistoryStore,
            NodeCounts, WorkflowHistoryStore,
        };

        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        store
            .create_with_attempt_locator(
                &make_task_record(task.as_str()),
                &TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        history
            .reserve(&AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: "code-review".into(),
                task_class: "workflow".into(),
                surface: ExecutionSurface::ServedTask,
                policy: "r2f0a".into(),
                workload_fingerprint: "shape-restart".into(),
                started_ms: 1,
                workload_fingerprint_complete: true,
                prompt_acceptance: "not_dispatched".into(),
                pinned: false,
            })
            .await
            .unwrap();
        let terminal = AttemptTerminal {
            completed_ms: 2_000,
            work_ms: 1,
            end_to_end_ms: 1,
            queue_ms: 0,
            cancellation_ms: 0,
            cleanup_ms: 0,
            finalization_ms: 0,
            outcome: "completed".into(),
            terminal_reason: "owner_finalized".into(),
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
            node_counts: NodeCounts::default(),
            policy_trigger_json: None,
            phase_durations: Vec::new(),
            telemetry_complete: true,
            monotonic_clock: true,
        };
        store
            .set_terminal_sequenced_pending(
                &task,
                &OperationId::parse("op-boot-terminal").unwrap(),
                TaskRecordStatus::Completed,
                Some("done"),
                None,
                terminal.completed_ms,
                &identity.attempt_id,
                &terminal,
            )
            .await
            .unwrap();
        assert_eq!(
            store.get(&task).await.unwrap().unwrap().status,
            TaskRecordStatus::Working
        );

        let selected: Arc<dyn WorkflowHistoryStore> = history.clone();
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: None,
            workflows: Arc::new(HashMap::new()),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(crate::clock::SystemClock),
            observer: Arc::new(bridge_observ::NoopObserver),
            workflow_history: Some(Ok(selected)),
            workflow_admission: None,
        };
        assert!(reconcile_pending_terminal_projections(&deps).await);
        assert_eq!(
            store.get(&task).await.unwrap().unwrap().status,
            TaskRecordStatus::Completed
        );
        assert_eq!(
            history
                .attempt(&identity.attempt_id)
                .await
                .unwrap()
                .unwrap()
                .terminal,
            Some(terminal)
        );
        assert!(reconcile_pending_terminal_projections(&deps).await);
    }
    #[tokio::test]
    async fn successful_summary_balances_workflow_completion_exactly_once() {
        use bridge_core::task_store::{MemoryTaskStore, TaskAttemptLocator, TaskStore};
        use bridge_core::workflow_history::{
            AttemptReservation, ExecutionSurface, MemoryWorkflowHistoryStore, WorkflowHistoryStore,
        };

        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        store
            .create_with_attempt_locator(
                &make_task_record(task.as_str()),
                &TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        history
            .reserve(&AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: "code-review".into(),
                task_class: "workflow".into(),
                surface: ExecutionSurface::ServedTask,
                policy: "r2f0a".into(),
                workload_fingerprint: "shape-success".into(),
                started_ms: 1,
                workload_fingerprint_complete: true,
                prompt_acceptance: "not_dispatched".into(),
                pinned: false,
            })
            .await
            .unwrap();
        let observer = Arc::new(WorkflowCompletionCounts::default());
        let barrier = workflow_terminal_summary_barrier(
            Some(history.clone()),
            AttemptTelemetryState::default(),
            store.clone(),
            task.clone(),
            identity.clone(),
            observer.clone(),
            "code-review".into(),
            std::time::Instant::now(),
            0,
        );
        let mut sink = DetachedProgressSink::new(store, task, Arc::new(TaskProgressHub::new()))
            .with_terminal_barrier(Some(barrier));
        let stream: WorkflowStream = Box::pin(futures::stream::iter(vec![
            Ok(WorkflowEvent::CleanupObserved {
                disposition: WorkflowCleanupDisposition::NotNeeded,
                duration_ms: 0,
            }),
            Ok(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output: "done".into(),
            }),
        ]));

        assert!(drain_workflow(stream, &mut sink).await.unwrap());
        assert_eq!(observer.values(), (1, 1, 0, 0, 0));
        assert!(history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .is_some());
    }
    #[tokio::test]
    async fn detached_sink_persists_and_publishes_node_usage() {
        use crate::detached::{FrameKind, TaskProgressHub};
        use bridge_core::orch::UsageSnapshot;
        use bridge_core::task_store::{MemoryTaskStore, TaskRecord, TaskStore};

        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("t-frame").unwrap();
        store
            .create(&TaskRecord {
                id: task.clone(),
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
                session_cwd: None,
                batch_id: None,
                item_id: None,
                artifacts_purged_at: None,
            })
            .await
            .unwrap();

        let hub = Arc::new(TaskProgressHub::new());
        let mut rx = hub.subscribe();
        let mut sink = DetachedProgressSink::new(store.clone(), task.clone(), hub);

        let usage = UsageSnapshot {
            used: Some(123),
            size: Some(1000),
            cost: None,
            terminal: None,
            at_ms: 1,
        };
        sink.node_finished("member", true, "OUT", Some(&usage), None, None, None)
            .await
            .unwrap();

        let frame = rx.try_recv().unwrap();
        match frame.kind {
            FrameKind::NodeFinished { usage: Some(u), .. } => assert_eq!(u.used, Some(123)),
            other => panic!("expected NodeFinished with usage, got {other:?}"),
        }

        let cps = store.node_checkpoints(&task).await.unwrap();
        assert_eq!(cps[0].3.as_ref().unwrap().used, Some(123));
    }

    /// A `DetachedProgressSink` whose store's `put_node_checkpoint_sequenced`
    /// returns `Err` must propagate the error so `drain_workflow` aborts —
    /// preserving the W3b "checkpoint-write-failure ⇒ task Failed" contract.
    #[tokio::test]
    async fn detached_progress_sink_write_error_aborts_drain() {
        use crate::detached::TaskProgressHub;
        use bridge_core::ids::NodeId;
        use bridge_core::task_store::{
            MemoryTaskStore, ResumeClaim, TaskProgressSnapshot, TaskRecord, TaskRecordStatus,
            TaskStore,
        };

        /// A `TaskStore` wrapper that delegates everything to an inner
        /// `MemoryTaskStore` but makes `put_node_checkpoint_sequenced` always
        /// return `Err(StoreFailure)`.
        struct FailingCheckpointStore {
            inner: MemoryTaskStore,
        }

        #[async_trait::async_trait]
        impl bridge_core::harvest::HarvestAuditStore for FailingCheckpointStore {
            async fn commit_bundle(
                &self,
                raw: bridge_core::harvest::HarvestRawRecordV1,
                decision: bridge_core::harvest::HarvestSanitizationDecisionV1,
            ) -> Result<
                bridge_core::harvest::HarvestAuditCommit,
                bridge_core::harvest::HarvestAuditStoreError,
            > {
                self.inner.commit_bundle(raw, decision).await
            }

            async fn get_by_audit_id(
                &self,
                audit_id: &str,
            ) -> Result<
                Option<bridge_core::harvest::HarvestAuditBundleV1>,
                bridge_core::harvest::HarvestAuditStoreError,
            > {
                self.inner.get_by_audit_id(audit_id).await
            }

            async fn get_by_attempt_key(
                &self,
                run_id: &str,
                node_id: &str,
                attempt_id: u32,
                turn_id: &str,
            ) -> Result<
                Option<bridge_core::harvest::HarvestAuditBundleV1>,
                bridge_core::harvest::HarvestAuditStoreError,
            > {
                self.inner
                    .get_by_attempt_key(run_id, node_id, attempt_id, turn_id)
                    .await
            }

            async fn list_by_task_id(
                &self,
                task_id: &str,
                after_audit_id: Option<&str>,
                limit: u32,
            ) -> Result<
                Vec<bridge_core::harvest::HarvestAuditBundleV1>,
                bridge_core::harvest::HarvestAuditStoreError,
            > {
                self.inner
                    .list_by_task_id(task_id, after_audit_id, limit)
                    .await
            }
        }

        #[async_trait::async_trait]
        impl TaskStore for FailingCheckpointStore {
            async fn create(&self, rec: &TaskRecord) -> Result<(), BridgeError> {
                self.inner.create(rec).await
            }
            async fn set_terminal(
                &self,
                id: &TaskId,
                status: TaskRecordStatus,
                result: Option<&str>,
                error: Option<&str>,
                updated_ms: i64,
            ) -> Result<(), BridgeError> {
                self.inner
                    .set_terminal(id, status, result, error, updated_ms)
                    .await
            }
            async fn get(&self, id: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
                self.inner.get(id).await
            }
            async fn list(&self, limit: usize) -> Result<Vec<TaskRecord>, BridgeError> {
                self.inner.list(limit).await
            }
            async fn sweep_interrupted(&self, updated_ms: i64) -> Result<u64, BridgeError> {
                self.inner.sweep_interrupted(updated_ms).await
            }
            async fn cancel_if_working(
                &self,
                id: &TaskId,
                updated_ms: i64,
            ) -> Result<bool, BridgeError> {
                self.inner.cancel_if_working(id, updated_ms).await
            }
            async fn put_node_checkpoint(
                &self,
                task: &TaskId,
                node: &bridge_core::ids::NodeId,
                output: &str,
                ok: bool,
                ts: i64,
            ) -> Result<(), BridgeError> {
                self.inner
                    .put_node_checkpoint(task, node, output, ok, ts)
                    .await
            }
            async fn node_checkpoints(
                &self,
                task: &TaskId,
            ) -> Result<
                Vec<(
                    bridge_core::ids::NodeId,
                    String,
                    bool,
                    Option<bridge_core::orch::UsageSnapshot>,
                )>,
                BridgeError,
            > {
                self.inner.node_checkpoints(task).await
            }
            async fn claim_resume_attempt(
                &self,
                task: &TaskId,
                cap: u32,
                now_ms: i64,
            ) -> Result<ResumeClaim, BridgeError> {
                self.inner.claim_resume_attempt(task, cap, now_ms).await
            }
            async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
                self.inner.working_tasks().await
            }
            async fn record_node_started(
                &self,
                task: &TaskId,
                node: &bridge_core::ids::NodeId,
                operation_id: &bridge_core::ids::OperationId,
                ts: i64,
            ) -> Result<i64, BridgeError> {
                self.inner
                    .record_node_started(task, node, operation_id, ts)
                    .await
            }
            /// Always fails — used to test the W3b abort-on-write-failure contract.
            #[allow(clippy::too_many_arguments)]
            async fn put_node_checkpoint_sequenced(
                &self,
                _task: &TaskId,
                _node: &bridge_core::ids::NodeId,
                _operation_id: &bridge_core::ids::OperationId,
                _output: &str,
                _ok: bool,
                _ts: i64,
                _usage: Option<&bridge_core::orch::UsageSnapshot>,
            ) -> Result<i64, BridgeError> {
                Err(BridgeError::StoreFailure)
            }
            async fn set_terminal_sequenced(
                &self,
                task: &TaskId,
                operation_id: &bridge_core::ids::OperationId,
                status: TaskRecordStatus,
                result: Option<&str>,
                error: Option<&str>,
                ts: i64,
            ) -> Result<i64, BridgeError> {
                self.inner
                    .set_terminal_sequenced(task, operation_id, status, result, error, ts)
                    .await
            }
            async fn journal_from(
                &self,
                task: &TaskId,
                after_seq: i64,
            ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
                self.inner.journal_from(task, after_seq).await
            }
            async fn progress_snapshot(
                &self,
                task: &TaskId,
            ) -> Result<TaskProgressSnapshot, BridgeError> {
                self.inner.progress_snapshot(task).await
            }
        }

        let failing_store: Arc<dyn TaskStore> = Arc::new(FailingCheckpointStore {
            inner: MemoryTaskStore::new(),
        });
        let task_id = TaskId::parse("t-fail").unwrap();
        failing_store
            .create(&make_task_record("t-fail"))
            .await
            .unwrap();

        let hub = Arc::new(TaskProgressHub::new());
        let mut rx = hub.subscribe(); // subscribe BEFORE the hub is moved into the sink
        let mut sink = DetachedProgressSink::new(failing_store.clone(), task_id.clone(), hub);

        let a = NodeId::parse("a").unwrap();
        // NodeStarted succeeds (record_node_started delegates to inner);
        // NodeFinished calls put_node_checkpoint_sequenced which always errors.
        let events = vec![
            Ok(WorkflowEvent::NodeStarted {
                node: a.clone(),
                selection: None,
            }),
            Ok(WorkflowEvent::NodeFinished {
                node: a.clone(),
                ok: true,
                output: "out-a".into(),
                usage: None,
                terminal_json: None,
                policy_trigger_json: None,
                policy_trigger_barrier_result: None,
            }),
            Ok(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output: "done".into(),
            }),
        ];
        let stream: WorkflowStream = Box::pin(futures::stream::iter(events));
        let result = drain_workflow(stream, &mut sink).await;
        assert!(
            result.is_err(),
            "drain_workflow must return Err when checkpoint write fails"
        );

        // Durable-first: the failed NodeFinished must NOT have published a frame.
        // Only the successful NodeStarted should have reached the subscriber.
        match rx.try_recv() {
            Ok(f) => assert!(
                matches!(f.kind, FrameKind::NodeStarted { .. }),
                "first frame should be the NodeStarted that persisted successfully"
            ),
            Err(e) => panic!("expected the NodeStarted frame, got {e:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "no frame may be published after the write failure (no-publish-on-error)"
        );
    }

    #[tokio::test]
    async fn detached_rich_sink_persists_diagnostic_without_live_frame() {
        use bridge_core::diagnostics::{
            DiagnosticEvent, DiagnosticPhase, DiagnosticRedactor, PersistedPhaseTransition,
            PersistedPhaseTransitionInput, PhaseStatus,
        };
        use bridge_core::ids::OperationId;
        use bridge_core::orch::{OrchEventKind, ProgressPayload};
        use bridge_core::ports::RichEventSink;
        use bridge_core::task_store::{MemoryTaskStore, TaskStore};

        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("t-diagnostic-live").unwrap();
        store
            .create(&make_task_record("t-diagnostic-live"))
            .await
            .unwrap();
        let hub = Arc::new(TaskProgressHub::new());
        let mut receiver = hub.subscribe();
        let sink = DetachedRichSink {
            store: store.clone(),
            task: task.clone(),
            op: OperationId::parse("op-t-diagnostic-live").unwrap(),
            hub,
            queue: std::sync::Mutex::new(VecDeque::new()),
        };
        let diagnostic = DiagnosticEvent::new(
            PersistedPhaseTransition::build(
                PersistedPhaseTransitionInput {
                    phase: DiagnosticPhase::Initialize,
                    status: PhaseStatus::Started,
                    at_ms: 42,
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

        sink.record(OrchEventKind::Progress {
            progress: ProgressPayload::diagnostic(diagnostic),
        });
        sink.record(OrchEventKind::Plan { entries: vec![] });
        sink.flush().await.unwrap();

        let events = store.journal_from(&task, -1).await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0].kind, OrchEventKind::Progress { .. }));
        assert!(matches!(events[1].kind, OrchEventKind::Plan { .. }));

        let frame = receiver.try_recv().unwrap();
        assert!(matches!(frame.kind, FrameKind::Plan { .. }));
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn detached_node_journals_rich_before_nodefinished() {
        use crate::detached::TaskProgressHub;
        use bridge_core::domain::{AgentEntry, AgentKind, Part, RegistrySnapshot};
        use bridge_core::ids::{AgentId, NodeId, OperationId, SessionId, WorkflowId};
        use bridge_core::orch::OrchEventKind;
        use bridge_core::ports::{
            AgentBackend, AgentRegistry, BackendStream, Lease, Resolved, RichEventSink, Update,
        };
        use bridge_core::task_store::{MemoryTaskStore, TaskStore};
        use bridge_workflow::executor::{WorkflowExecutor, WorkflowRunContext};
        use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};

        struct NoopLease;
        impl Lease for NoopLease {}

        struct RichBackend;

        #[async_trait::async_trait]
        impl AgentBackend for RichBackend {
            async fn prompt(
                &self,
                _session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                unreachable!("detached rich runs must call prompt_observed")
            }

            async fn prompt_observed(
                &self,
                _session: &SessionId,
                _parts: Vec<Part>,
                sink: Arc<dyn RichEventSink>,
            ) -> Result<BackendStream, BridgeError> {
                sink.record(OrchEventKind::ToolCall {
                    tool_call_id: "tc-1".into(),
                    title: "Read file".into(),
                    kind: "read".into(),
                    status: "completed".into(),
                    locations: vec!["src/lib.rs".into()],
                    content: None,
                });
                Ok(Box::pin(tokio_stream::iter(vec![
                    Ok(Update::Text("done".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])))
            }

            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        struct RichRegistry;

        #[async_trait::async_trait]
        impl AgentRegistry for RichRegistry {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(AgentEntry {
                        id: id.clone(),
                        cmd: Some("x".into()),
                        base_url: None,
                        api_key_env: None,
                        args: vec![],
                        kind: AgentKind::Acp,
                        model_provider: None,
                        model: None,
                        effort: None,
                        mode: None,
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
                        extensions: Default::default(),
                    }),
                    backend: Arc::new(RichBackend),
                    lease: Box::new(NoopLease),
                })
            }

            fn default_id(&self) -> AgentId {
                AgentId::parse("codex").unwrap()
            }

            async fn apply(&self, _snapshot: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }

            fn list(&self) -> Vec<AgentId> {
                vec![AgentId::parse("codex").unwrap()]
            }
        }

        fn kind_tag(kind: &OrchEventKind) -> &'static str {
            match kind {
                OrchEventKind::NodeStarted { .. } => "node_started",
                OrchEventKind::ToolCall { .. } => "tool_call",
                OrchEventKind::NodeFinished { .. } => "node_finished",
                OrchEventKind::Terminal { .. } => "terminal",
                OrchEventKind::HarvestSanitizationDecision { .. } => {
                    "harvest_sanitization_decision"
                }
                _ => "other",
            }
        }

        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("t-rich").unwrap();
        store.create(&make_task_record("t-rich")).await.unwrap();
        let hub = Arc::new(TaskProgressHub::new());
        let op = OperationId::parse(format!("op-{}", task.as_str())).unwrap();
        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("w").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: NodeId::parse("only").unwrap(),
                agent: AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".into(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        });
        let executor = WorkflowExecutor::new(Arc::new(RichRegistry));
        let ctx = WorkflowRunContext {
            session_cwd: None,
            make_rich_sink: Some(Arc::new(DetachedRichSinkFactory {
                store: store.clone(),
                task: task.clone(),
                op,
                hub: hub.clone(),
            })),
            ..WorkflowRunContext::default()
        };
        let stream = executor.run_from_with_context(
            graph,
            "input".into(),
            task.as_str().into(),
            CancellationToken::new(),
            std::collections::HashMap::new(),
            ctx,
        );
        let mut sink = DetachedProgressSink::new(store.clone(), task.clone(), hub);

        assert!(drain_workflow(stream, &mut sink).await.unwrap());

        let evs = store.journal_from(&task, -1).await.unwrap();
        let tags: Vec<&str> = evs
            .iter()
            .map(|e| kind_tag(&e.kind))
            .filter(|tag| *tag != "terminal")
            .collect();
        assert_eq!(tags, vec!["node_started", "tool_call", "node_finished"]);
    }
}
pub fn new_detached_task_id() -> TaskId {
    TaskId::parse(a2a::new_task_id()).expect("new_task_id is non-empty")
}

/// Build the optional workflow-history barrier that advances prompt acceptance
/// at the exact provider-poll boundary. A summary write can never cancel the
/// primary workload; failures are projected onto the exact durable locator.
pub fn workflow_prompt_dispatch_barrier(
    history: Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
    task_store: Arc<dyn TaskStore>,
    task: TaskId,
    attempt_id: bridge_core::ids::AttemptId,
    observer: Arc<dyn bridge_core::ports::Observer>,
) -> PromptDispatchBarrier {
    workflow_prompt_dispatch_barrier_with_state(
        history,
        task_store,
        task,
        attempt_id,
        observer,
        AttemptTelemetryState::default(),
    )
}

pub fn workflow_prompt_dispatch_barrier_with_state(
    history: Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
    task_store: Arc<dyn TaskStore>,
    task: TaskId,
    attempt_id: bridge_core::ids::AttemptId,
    observer: Arc<dyn bridge_core::ports::Observer>,
    telemetry: AttemptTelemetryState,
) -> PromptDispatchBarrier {
    Arc::new(move || {
        let history = history.clone();
        let task_store = task_store.clone();
        let task = task.clone();
        let attempt_id = attempt_id.clone();
        let observer = observer.clone();
        let telemetry = telemetry.clone();
        Box::pin(async move {
            if let Err(error) = history
                .mark_prompt_acceptance(&attempt_id, "dispatch_uncertain")
                .await
            {
                telemetry.record(error.reason);
                observer.record_workflow(
                    &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable {
                        reason: error.reason,
                    },
                );
                if let Err(marker_error) = task_store
                    .mark_attempt_telemetry_unavailable(&task, &attempt_id, error.reason)
                    .await
                {
                    tracing::warn!(
                        task = task.as_str(),
                        error = ?marker_error,
                        "workflow prompt telemetry marker persistence failed"
                    );
                }
            }
        })
    })
}

impl WorkflowCompletionGuard {
    fn new(
        observer: Arc<dyn bridge_core::ports::Observer>,
        identity: bridge_core::ids::AttemptIdentity,
        workflow: String,
    ) -> Self {
        observer.record_workflow(&bridge_core::ports::WorkflowObsEvent::Started {
            task_class: "workflow",
            surface: "served_task",
        });
        Self {
            observer,
            identity,
            workflow,
            settled: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn finish(&self, terminal: &bridge_core::workflow_history::AttemptTerminal) {
        if self
            .settled
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        self.observer
            .record_workflow(&bridge_core::ports::WorkflowObsEvent::Finished {
                attempt_id: &self.identity.attempt_id,
                workflow: &self.workflow,
                task_class: "workflow",
                surface: "served_task",
                policy: "r2f0a",
                outcome: &terminal.outcome,
                telemetry_complete: terminal.telemetry_complete,
                work_seconds: terminal.work_ms as f64 / 1000.0,
                end_to_end_seconds: terminal.end_to_end_ms as f64 / 1000.0,
            });
    }

    fn stop(&self) {
        if self
            .settled
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            self.observer
                .record_workflow(&bridge_core::ports::WorkflowObsEvent::Stopped {
                    task_class: "workflow",
                    surface: "served_task",
                });
        }
    }
}

impl Drop for WorkflowCompletionGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

impl TerminalSummaryBarrier {
    pub fn rich_sink_factory(&self) -> Arc<dyn bridge_core::ports::RichEventSinkFactory> {
        self.inner.attempt_telemetry.clone()
    }

    fn attempt_id(&self) -> &bridge_core::ids::AttemptId {
        &self.inner.identity.attempt_id
    }

    async fn prepare_terminal(
        &self,
        workflow_outcome: bridge_core::execution_policy::WorkflowDurableOutcomeV1,
        cleanup_disposition: &str,
        cleanup_ms: u64,
    ) -> bridge_core::workflow_history::AttemptTerminal {
        use bridge_core::workflow_history::{LedgerUnavailableReason as R, NodeCounts};

        let prefinal_ms = self.inner.clock.elapsed_ms();
        let queue_ms = self.inner.queue_ms.min(prefinal_ms);
        let cleanup_ms = cleanup_ms.min(prefinal_ms.saturating_sub(queue_ms));
        let work_ms = prefinal_ms
            .saturating_sub(queue_ms)
            .saturating_sub(cleanup_ms);
        let (node_counts, node_counts_complete) = match (
            self.inner
                .task_store
                .node_checkpoints(&self.inner.task)
                .await,
            self.inner
                .task_store
                .node_terminal_evidence(&self.inner.task)
                .await,
        ) {
            (Ok(checkpoints), Ok(evidence)) if checkpoints.len() == evidence.len() => {
                let decoded = evidence
                    .iter()
                    .map(|evidence| {
                        bridge_core::execution_policy::NodeTerminalV1::decode_canonical(
                            evidence.terminal_json.as_bytes(),
                        )
                        .map_err(|_| BridgeError::StoreFailure)
                    })
                    .collect::<Result<Vec<_>, _>>();
                match decoded.and_then(|terminals| {
                    structured_node_counts_v1(terminals.iter()).map(|counts| (counts, true))
                }) {
                    Ok(result) => result,
                    Err(error) => {
                        tracing::warn!(
                            task = self.inner.task.as_str(),
                            error = ?error,
                            "workflow structured node-count finalization failed"
                        );
                        self.inner.telemetry.record(R::Io);
                        (NodeCounts::default(), false)
                    }
                }
            }
            (Ok(checkpoints), Ok(evidence)) if evidence.is_empty() => (
                NodeCounts {
                    completed: u32::try_from(
                        checkpoints.iter().filter(|(_, _, ok, _)| *ok).count(),
                    )
                    .unwrap_or(u32::MAX),
                    failed: u32::try_from(checkpoints.iter().filter(|(_, _, ok, _)| !*ok).count())
                        .unwrap_or(u32::MAX),
                    ..NodeCounts::default()
                },
                true,
            ),
            (Ok(_), Ok(_)) => (NodeCounts::default(), false),
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(
                    task = self.inner.task.as_str(),
                    error = ?error,
                    "workflow node-count finalization failed"
                );
                self.inner.telemetry.record(R::Io);
                (NodeCounts::default(), false)
            }
        };
        let (policy_trigger_json, trigger_complete) = match self
            .inner
            .task_store
            .workflow_task_evidence(&self.inner.task)
            .await
        {
            Ok(evidence) => (evidence.policy_trigger_json, true),
            Err(error) => {
                tracing::warn!(
                    task = self.inner.task.as_str(),
                    error = ?error,
                    "workflow trigger finalization failed"
                );
                self.inner.telemetry.record(R::Io);
                (None, false)
            }
        };
        let outcome = workflow_outcome.as_str();
        let _ = self.inner.attempt_telemetry.recorder().record(
            bridge_core::attempt_activity::AttemptPhase::TerminalStore,
            bridge_core::attempt_activity::ActivityReason::ProducerTerminal,
            1,
        );
        let activity_complete = self
            .inner
            .attempt_telemetry
            .recorder()
            .tally()
            .is_some_and(|tally| !tally.overflowed);
        let telemetry_complete = self.inner.telemetry.reason().is_none()
            && node_counts_complete
            && trigger_complete
            && activity_complete;
        let mut terminal = measured_workflow_terminal_from_elapsed(
            self.inner.clock.elapsed_ms(),
            work_ms,
            bridge_core::task_store::system_wall_now_ms(),
            outcome,
            node_counts,
            telemetry_complete,
            queue_ms,
            cleanup_ms,
            cleanup_disposition,
        );
        apply_workflow_terminal_evidence(
            &mut terminal,
            workflow_outcome,
            self.inner.attempt_telemetry.evidence().as_ref(),
        );
        terminal.policy_trigger_json = policy_trigger_json;
        terminal.degraded = terminal.outcome != "completed" || !terminal.telemetry_complete;
        terminal
    }

    async fn settle_terminal(
        &self,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> TerminalBarrierSettlement {
        use bridge_core::workflow_history::{LedgerUnavailableReason as R, TerminalWrite};

        let summary_ready = match &self.inner.history {
            Some(history) => match history
                .terminalize(&self.inner.identity.attempt_id, terminal)
                .await
            {
                Ok(TerminalWrite::Applied) => {
                    self.inner.completion.finish(terminal);
                    true
                }
                Ok(TerminalWrite::Replayed) => {
                    self.inner.completion.stop();
                    true
                }
                Ok(TerminalWrite::Conflict) => {
                    self.inner.telemetry.record(R::Collision);
                    self.inner.completion.stop();
                    false
                }
                Err(error) => {
                    self.inner.telemetry.record(error.reason);
                    self.inner.completion.stop();
                    false
                }
            },
            None => {
                self.inner.telemetry.record(R::Open);
                self.inner.completion.stop();
                false
            }
        };

        let telemetry_unavailable = self.inner.telemetry.reason();
        let marker_ready = if let Some(reason) = telemetry_unavailable {
            self.inner.observer().record_workflow(
                &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason },
            );
            match self
                .inner
                .task_store
                .mark_attempt_telemetry_unavailable(
                    &self.inner.task,
                    &self.inner.identity.attempt_id,
                    reason,
                )
                .await
            {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(
                        task = self.inner.task.as_str(),
                        error = ?error,
                        "workflow terminal telemetry marker persistence failed"
                    );
                    false
                }
            }
        } else {
            false
        };

        if summary_ready {
            if let Some(tally) = self.inner.attempt_telemetry.recorder().tally() {
                if let Some(history) = &self.inner.history {
                    if let Err(error) = history
                        .record_activity_tally(&self.inner.identity.attempt_id, &tally)
                        .await
                    {
                        tracing::warn!(
                            task = self.inner.task.as_str(),
                            error = ?error,
                            "workflow activity enrichment persistence failed"
                        );
                    }
                }
            }
        }

        TerminalBarrierSettlement {
            telemetry_unavailable,
            projection_ready: summary_ready || marker_ready,
        }
    }
}

impl TerminalSummaryBarrierInner {
    fn observer(&self) -> &dyn bridge_core::ports::Observer {
        self.completion.observer.as_ref()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn workflow_terminal_summary_barrier(
    history: Option<Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>>,
    telemetry: AttemptTelemetryState,
    task_store: Arc<dyn TaskStore>,
    task: TaskId,
    identity: bridge_core::ids::AttemptIdentity,
    observer: Arc<dyn bridge_core::ports::Observer>,
    workflow: String,
    started: std::time::Instant,
    queue_ms: u64,
) -> TerminalSummaryBarrier {
    let completion = WorkflowCompletionGuard::new(observer, identity.clone(), workflow);
    let clock: Arc<dyn bridge_core::attempt_activity::MonotonicClock> =
        Arc::new(bridge_core::attempt_activity::SystemMonotonicClock::starting_at(started));
    let attempt_telemetry = Arc::new(
        bridge_core::attempt_activity::AttemptTelemetrySinkFactory::with_clock(
            identity.attempt_id.as_str(),
            clock.clone(),
        ),
    );
    TerminalSummaryBarrier {
        inner: Arc::new(TerminalSummaryBarrierInner {
            history,
            telemetry,
            task_store,
            task,
            identity,
            clock,
            queue_ms,
            completion,
            attempt_telemetry,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_terminal_projection(
    store: &Arc<dyn TaskStore>,
    task: &TaskId,
    operation_id: &OperationId,
    status: bridge_core::task_store::TaskRecordStatus,
    result: Option<&str>,
    error: Option<&str>,
    ts: i64,
    workflow_outcome: bridge_core::execution_policy::WorkflowDurableOutcomeV1,
    terminal_barrier: Option<&TerminalSummaryBarrier>,
    cleanup_disposition: &str,
    cleanup_ms: u64,
) -> Result<TerminalProjectionCommit, BridgeError> {
    let Some(barrier) = terminal_barrier else {
        if workflow_outcome
            == bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded
        {
            return Err(BridgeError::StoreFailure);
        }
        let seq = store
            .set_terminal_sequenced(task, operation_id, status, result, error, ts)
            .await?;
        return Ok(TerminalProjectionCommit {
            seq,
            telemetry_unavailable: None,
            workflow_outcome,
            output: result.or(error).unwrap_or("").to_string(),
        });
    };

    let terminal = match store.pending_terminal_projection(task).await? {
        Some(pending) => {
            if pending.attempt_id != *barrier.attempt_id() {
                return Err(BridgeError::StoreFailure);
            }
            pending.terminal
        }
        None => {
            barrier
                .prepare_terminal(workflow_outcome, cleanup_disposition, cleanup_ms)
                .await
        }
    };
    let terminal_outcome =
        bridge_core::execution_policy::WorkflowDurableOutcomeV1::parse_closed(&terminal.outcome)
            .ok_or(BridgeError::StoreFailure)?;
    let projection_status = match terminal_outcome {
        bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
        | bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
            TaskRecordStatus::Completed
        }
        bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
            TaskRecordStatus::Canceled
        }
        bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
            TaskRecordStatus::Interrupted
        }
        bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed => TaskRecordStatus::Failed,
    };
    let projection_result = if projection_status == TaskRecordStatus::Completed {
        result
    } else {
        None
    };
    let projection_error = if matches!(
        projection_status,
        TaskRecordStatus::Failed | TaskRecordStatus::Interrupted
    ) {
        error.or(Some(terminal.terminal_reason.as_str()))
    } else {
        None
    };
    let projection_output = projection_result
        .or(projection_error)
        .unwrap_or("")
        .to_string();
    let seq = store
        .set_terminal_sequenced_pending(
            task,
            operation_id,
            projection_status,
            projection_result,
            projection_error,
            ts,
            barrier.attempt_id(),
            &terminal,
        )
        .await?;
    let settlement = barrier.settle_terminal(&terminal).await;
    if !settlement.projection_ready {
        return Err(BridgeError::StoreFailure);
    }
    store
        .mark_terminal_projection_ready(task, barrier.attempt_id())
        .await?;
    Ok(TerminalProjectionCommit {
        seq,
        telemetry_unavailable: settlement.telemetry_unavailable,
        workflow_outcome: terminal_outcome,
        output: projection_output,
    })
}

fn apply_workflow_terminal_evidence(
    terminal: &mut bridge_core::workflow_history::AttemptTerminal,
    workflow_outcome: bridge_core::execution_policy::WorkflowDurableOutcomeV1,
    evidence: &bridge_core::terminal_evidence::WorkflowTurnEvidenceCollector,
) {
    use bridge_core::terminal_evidence::{
        resolve_terminal, EvidenceCapability, EvidenceCompleteness, FinalPresence,
        ProducerTerminal, PromptRpcObservation, TerminalObservation,
    };

    let counts = evidence.counts();
    terminal.terminal_evidence_counts = counts;
    if counts.overflowed {
        terminal.degraded = true;
        terminal.telemetry_complete = false;
    }
    let Some((
        capability,
        completeness,
        producer,
        final_presence,
        drained,
        child_liveness,
        deliverable_final_present,
    )) = evidence.single_turn()
    else {
        terminal.producer_terminal = "unknown".into();
        terminal.final_message = "unknown".into();
        terminal.process_liveness = "unknown".into();
        terminal.terminal_evidence_capability = if counts.reached == 0 {
            "not_applicable"
        } else {
            "unknown"
        }
        .into();
        terminal.terminal_evidence_version = "none".into();
        terminal.terminal_evidence_source = "none".into();
        terminal.terminal_evidence_complete = counts.reached == 0;
        terminal.terminal_reason = "owner_finalized".into();
        return;
    };

    terminal.producer_terminal = match producer {
        ProducerTerminal::Unknown => "unknown",
        ProducerTerminal::Completed => "completed",
        ProducerTerminal::Interrupted => "interrupted",
        ProducerTerminal::Failed => "failed",
    }
    .into();
    terminal.final_message = match final_presence {
        FinalPresence::Unknown => "unknown",
        FinalPresence::Nonempty => "nonempty",
        FinalPresence::Absent => "absent",
    }
    .into();
    terminal.process_liveness = match child_liveness {
        bridge_core::terminal_evidence::AcpChildLiveness::Unknown => "unknown",
        bridge_core::terminal_evidence::AcpChildLiveness::Live => "live",
        bridge_core::terminal_evidence::AcpChildLiveness::Exited => "exited",
    }
    .into();
    terminal.terminal_evidence_capability = match capability {
        EvidenceCapability::Unsupported => "unsupported",
        EvidenceCapability::MalformedAdvertisement | EvidenceCapability::V1 => "v1",
    }
    .into();
    terminal.terminal_evidence_version = match capability {
        EvidenceCapability::Unsupported => "none",
        EvidenceCapability::MalformedAdvertisement | EvidenceCapability::V1 => "v1",
    }
    .into();
    terminal.terminal_evidence_source = if completeness == EvidenceCompleteness::Complete {
        "adapter"
    } else {
        "none"
    }
    .into();
    terminal.terminal_evidence_complete = completeness == EvidenceCompleteness::Complete;
    terminal.telemetry_complete &= capability == EvidenceCapability::Unsupported
        || completeness == EvidenceCompleteness::Complete;
    terminal.terminal_reason = "owner_finalized".into();

    if capability == EvidenceCapability::V1 {
        let resolved = resolve_terminal(TerminalObservation {
            capability,
            completeness,
            producer,
            final_presence,
            prompt_rpc: if matches!(
                workflow_outcome,
                bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
                    | bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded
            ) {
                PromptRpcObservation::Resolved
            } else {
                PromptRpcObservation::RejectedAcceptedOrUncertain
            },
            ordered_notifications_drained: drained,
            deliverable_final_present,
            child_liveness,
        });
        terminal.outcome = if workflow_outcome
            == bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded
            && resolved.outcome.as_str() == "completed"
        {
            "completed_degraded".into()
        } else {
            resolved.outcome.as_str().into()
        };
        terminal.terminal_reason = resolved.reason.as_str().into();
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn measured_workflow_terminal(
    started: std::time::Instant,
    work_ms: u64,
    completed_ms: i64,
    outcome: &str,
    node_counts: bridge_core::workflow_history::NodeCounts,
    telemetry_complete: bool,
    queue_ms: u64,
    cleanup_ms: u64,
    cleanup_disposition: &str,
) -> bridge_core::workflow_history::AttemptTerminal {
    let end_to_end_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    measured_workflow_terminal_from_elapsed(
        end_to_end_ms,
        work_ms,
        completed_ms,
        outcome,
        node_counts,
        telemetry_complete,
        queue_ms,
        cleanup_ms,
        cleanup_disposition,
    )
}

#[allow(clippy::too_many_arguments)]
fn measured_workflow_terminal_from_elapsed(
    end_to_end_ms: u64,
    work_ms: u64,
    completed_ms: i64,
    outcome: &str,
    node_counts: bridge_core::workflow_history::NodeCounts,
    telemetry_complete: bool,
    queue_ms: u64,
    cleanup_ms: u64,
    cleanup_disposition: &str,
) -> bridge_core::workflow_history::AttemptTerminal {
    let queue_ms = queue_ms.min(end_to_end_ms);
    let after_queue = end_to_end_ms.saturating_sub(queue_ms);
    let cleanup_ms = cleanup_ms.min(after_queue);
    let work_ms = work_ms.min(after_queue.saturating_sub(cleanup_ms));
    let finalization_ms = after_queue
        .saturating_sub(cleanup_ms)
        .saturating_sub(work_ms);
    bridge_core::workflow_history::AttemptTerminal {
        completed_ms,
        work_ms,
        end_to_end_ms,
        queue_ms,
        cancellation_ms: 0,
        cleanup_ms,
        finalization_ms,
        outcome: outcome.into(),
        terminal_reason: outcome.into(),
        producer_terminal: "unknown".into(),
        final_message: "unknown".into(),
        process_liveness: "unknown".into(),
        terminal_evidence_capability: "unsupported".into(),
        terminal_evidence_version: "none".into(),
        terminal_evidence_source: "none".into(),
        terminal_evidence_complete: false,
        terminal_evidence_counts: Default::default(),
        degraded: outcome != "completed",
        prompt_acceptance: "unknown".into(),
        cleanup_disposition: cleanup_disposition.into(),
        node_counts,
        policy_trigger_json: None,
        phase_durations: vec![
            bridge_core::workflow_history::PhaseDuration {
                phase: "queue".into(),
                duration_ms: queue_ms,
            },
            bridge_core::workflow_history::PhaseDuration {
                phase: "work".into(),
                duration_ms: work_ms,
            },
            bridge_core::workflow_history::PhaseDuration {
                phase: "cleanup".into(),
                duration_ms: cleanup_ms,
            },
            bridge_core::workflow_history::PhaseDuration {
                phase: "finalization".into(),
                duration_ms: finalization_ms,
            },
        ],
        telemetry_complete,
        monotonic_clock: true,
    }
}

/// Finalize a detached task through the SEQUENCED store path, optionally publishing a
/// `Terminal` frame to the task's progress hub, and ALWAYS removing the hub from
/// `progress_hubs` (so the in-memory hub never leaks). Used by every detached terminal
/// transition EXCEPT the runner's `Ok(true)` happy path (where the `DetachedProgressSink`
/// already wrote+published the sequenced terminal — see `spawn_detached_workflow`).
///
/// Because the terminal is written via `set_terminal_sequenced`, `terminal_seq` is never
/// left NULL on any detached path (the reattach snapshot requirement). On a path where no
/// hub was ever inserted (e.g. the pre-spawn unknown-workflow reject), pass `hub: None`.
pub async fn finalize_detached(
    store: &Arc<dyn bridge_core::task_store::TaskStore>,
    progress_hubs: &Arc<tokio::sync::Mutex<HashMap<TaskId, Arc<TaskProgressHub>>>>,
    task: &TaskId,
    status: bridge_core::task_store::TaskRecordStatus,
    result: Option<&str>,
    error: Option<&str>,
    hub: Option<&Arc<TaskProgressHub>>,
) -> Result<(), BridgeError> {
    finalize_detached_with_barrier(
        store,
        progress_hubs,
        task,
        status,
        result,
        error,
        hub,
        None,
        "unknown",
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn finalize_detached_with_barrier(
    store: &Arc<dyn bridge_core::task_store::TaskStore>,
    progress_hubs: &Arc<tokio::sync::Mutex<HashMap<TaskId, Arc<TaskProgressHub>>>>,
    task: &TaskId,
    status: bridge_core::task_store::TaskRecordStatus,
    result: Option<&str>,
    error: Option<&str>,
    hub: Option<&Arc<TaskProgressHub>>,
    terminal_barrier: Option<&TerminalSummaryBarrier>,
    cleanup_disposition: &'static str,
) -> Result<(), BridgeError> {
    use bridge_core::task_store::TaskRecordStatus;
    let operation_id = bridge_core::ids::OperationId::parse(format!("op-{}", task.as_str()))?;
    let write = commit_terminal_projection(
        store,
        task,
        &operation_id,
        status,
        result,
        error,
        now_ms(),
        match status {
            TaskRecordStatus::Completed => {
                bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
            }
            TaskRecordStatus::Failed | TaskRecordStatus::Working => {
                bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed
            }
            TaskRecordStatus::Canceled => {
                bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled
            }
            TaskRecordStatus::Interrupted => {
                bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted
            }
        },
        terminal_barrier,
        cleanup_disposition,
        0,
    )
    .await;
    if let (Ok(commit), Some(hub)) = (&write, hub) {
        // Publish the telemetry marker after primary and summary durability, but
        // before the terminal projection. Reattach synthesizes the same marker
        // from the durable locator.
        if let Some(reason) = commit.telemetry_unavailable {
            hub.publish(WorkflowProgressFrame {
                v: 1,
                seq: commit.seq.saturating_sub(1),
                phase: Phase::Live,
                kind: FrameKind::TelemetryUnavailable { reason },
            });
        }
        // Publish the Terminal frame ONLY on a committed seq (durable-first).
        // Interrupted has no WorkflowOutcome analogue; the closest wire terminal is Failed.
        let outcome = match commit.workflow_outcome {
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed => {
                TerminalOutcome::Completed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                TerminalOutcome::CompletedDegraded
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                TerminalOutcome::Canceled
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed
            | bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                TerminalOutcome::Failed
            }
        };
        let output = commit.output.clone();
        hub.publish(WorkflowProgressFrame {
            v: 1,
            seq: commit.seq,
            phase: Phase::Live,
            kind: FrameKind::Terminal { outcome, output },
        });
    }
    // ALWAYS remove the hub, even on write error (I-1: the hub never leaks).
    progress_hubs.lock().await.remove(task);
    write.map(|_| ())
}

/// Spawn the finalizer-guarded background runner for a detached workflow. Returns
/// the JoinHandle so callers/tests can await completion. The caller MUST have
/// already `create`d the Working row and registered the token in `workflow_cancels`.
///
/// The caller supplies the already-resolved `graph` (fresh submit: resolved from
/// `deps.workflows` at submit time; boot resume: deserialized from the stored spec),
/// the `input` string (pre-joined text), the `run_id` (fresh submit: task id; boot
/// resume: `"{task}-resume-{n}"`), and a `seed` of already-completed node outputs
/// (fresh submit: empty; boot resume: checkpoints from the store). With an empty
/// seed, `run_from` is behaviorally identical to `run`.
#[allow(clippy::too_many_arguments)]
pub fn spawn_detached_workflow(
    deps: &DetachedDeps,
    task: TaskId,
    input: String,
    graph: Arc<WorkflowGraph>,
    run_id: String,
    token: CancellationToken,
    seed: HashMap<String, (String, bool, Option<bridge_core::orch::UsageSnapshot>)>,
    ctx: WorkflowRunContext,
    hub: Arc<TaskProgressHub>,
) -> tokio::task::JoinHandle<bool> {
    spawn_detached_workflow_with_prompt_dispatch(
        deps, task, input, graph, run_id, token, seed, ctx, hub, None,
    )
}

/// Spawn a detached workflow with an optional fail-open prompt telemetry
/// barrier. Kept separate from the compatibility wrapper so downstream callers
/// using the original function remain source compatible.
#[allow(clippy::too_many_arguments)]
pub fn spawn_detached_workflow_with_prompt_dispatch(
    deps: &DetachedDeps,
    task: TaskId,
    input: String,
    graph: Arc<WorkflowGraph>,
    run_id: String,
    token: CancellationToken,
    seed: HashMap<String, (String, bool, Option<bridge_core::orch::UsageSnapshot>)>,
    ctx: WorkflowRunContext,
    hub: Arc<TaskProgressHub>,
    prompt_dispatch: Option<PromptDispatchBarrier>,
) -> tokio::task::JoinHandle<bool> {
    spawn_detached_workflow_with_attempt_barriers(
        deps,
        task,
        input,
        graph,
        run_id,
        token,
        seed,
        ctx,
        hub,
        prompt_dispatch,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_detached_workflow_with_attempt_barriers(
    deps: &DetachedDeps,
    task: TaskId,
    input: String,
    graph: Arc<WorkflowGraph>,
    run_id: String,
    token: CancellationToken,
    seed: HashMap<String, (String, bool, Option<bridge_core::orch::UsageSnapshot>)>,
    ctx: WorkflowRunContext,
    hub: Arc<TaskProgressHub>,
    prompt_dispatch: Option<PromptDispatchBarrier>,
    terminal_barrier: Option<TerminalSummaryBarrier>,
) -> tokio::task::JoinHandle<bool> {
    spawn_detached_workflow_accounted(
        deps,
        task,
        input,
        graph,
        run_id,
        token,
        seed,
        ctx,
        hub,
        prompt_dispatch,
        terminal_barrier,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_bound_detached_workflow_with_attempt_barriers(
    deps: &DetachedDeps,
    task: TaskId,
    input: String,
    graph: Arc<WorkflowGraph>,
    run_id: String,
    token: CancellationToken,
    seed: HashMap<String, (String, bool, Option<bridge_core::orch::UsageSnapshot>)>,
    ctx: WorkflowRunContext,
    hub: Arc<TaskProgressHub>,
    prompt_dispatch: Option<PromptDispatchBarrier>,
    terminal_barrier: Option<TerminalSummaryBarrier>,
    authority: bridge_workflow::admission::AdmittedWorkflowRunV1,
) -> tokio::task::JoinHandle<bool> {
    spawn_detached_workflow_accounted(
        deps,
        task,
        input,
        graph,
        run_id,
        token,
        seed,
        ctx,
        hub,
        prompt_dispatch,
        terminal_barrier,
        Some(authority),
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_bound_detached_workflow_v2_resume_with_attempt_barriers(
    deps: &DetachedDeps,
    task: TaskId,
    input: String,
    graph: Arc<WorkflowGraph>,
    run_id: String,
    token: CancellationToken,
    seed: StructuredWorkflowSeedV1,
    ctx: WorkflowRunContext,
    hub: Arc<TaskProgressHub>,
    prompt_dispatch: Option<PromptDispatchBarrier>,
    terminal_barrier: Option<TerminalSummaryBarrier>,
    authority: bridge_workflow::admission::AdmittedWorkflowRunV1,
) -> tokio::task::JoinHandle<bool> {
    let legacy_seed = seed
        .nodes
        .iter()
        .map(|(node, checkpoint)| {
            (
                node.as_str().to_owned(),
                (
                    checkpoint.output.clone(),
                    checkpoint.ok,
                    checkpoint.usage.clone(),
                ),
            )
        })
        .collect();
    spawn_detached_workflow_accounted(
        deps,
        task,
        input,
        graph,
        run_id,
        token,
        legacy_seed,
        ctx,
        hub,
        prompt_dispatch,
        terminal_barrier,
        Some(authority),
        Some(seed),
        None,
    )
}

// Fresh candidate composition consumes the already admitted primary-store
// authority. It does not mint identity, bind chains, or reserve optional history.
async fn validate_fresh_candidates(
    deps: &DetachedDeps,
    task: &TaskId,
    authority: &bridge_workflow::admission::AdmittedWorkflowRunV1,
    accounting: Option<&WorkflowAccountingInvocationV1>,
) -> Result<(), BridgeError> {
    let spec = &authority.run_spec;
    let invocation = accounting.ok_or(BridgeError::InvalidStateTransition)?;
    let locator = deps
        .task_store
        .get_attempt_locator(task)
        .await?
        .ok_or(BridgeError::InvalidStateTransition)?;
    let record = deps
        .task_store
        .get(task)
        .await?
        .ok_or(BridgeError::InvalidStateTransition)?;
    // Every chain-bearing node must be present in the frozen graph. Selection
    // mints no reservation or provider authority; inspect each node's owner
    // without preparing a candidate, since the executor owns preparation.
    let chains = spec
        .fallback_chains
        .as_ref()
        .ok_or(BridgeError::InvalidStateTransition)?;
    let nodes: Vec<_> = spec
        .graph
        .nodes
        .iter()
        .filter(|node| chains.contains_key(&node.id))
        .collect();
    if nodes.is_empty() || nodes.len() != chains.len() {
        return Err(BridgeError::InvalidStateTransition);
    }
    for node in nodes {
        let selection = invocation.select(&node.id, &node.agent, "node", &Default::default())?;
        let selected = selection.selection();
        if locator.identity != selected.owner
            || selected.attribution.workflow.as_deref() != Some(spec.graph.id.as_str())
        {
            return Err(BridgeError::InvalidStateTransition);
        }
    }
    if locator.identity.ordinal != 0
        || locator.identity.parent_attempt_id.is_some()
        || locator.identity.execution_id.as_str() != task.as_str()
        || locator.identity.attempt_id != spec.attempt_id
        || record.workflow != spec.graph.id.as_str()
        || record.status != bridge_core::task_store::TaskRecordStatus::Working
        || record.workflow_spec_json.as_deref() != Some(encode_workflow_run_spec(spec)?.as_str())
        || spec.ledger_admission
            != bridge_core::execution_policy::LedgerAdmissionV1::DurablePrimaryTaskStore
    {
        return Err(BridgeError::InvalidStateTransition);
    }
    Ok(())
}

// This reconstructs retained checked evidence, rather than diagnosing a new
// provider failure. The executor verifies exact equality with the rejection
// returned by FrozenFallbackInvocationV1::restore before retaining this error.
fn rehydrate_checked_candidate_rejection(
    diagnostic: &bridge_core::diagnostics::FailureDiagnostic,
) -> BridgeError {
    BridgeError::agent_failure(diagnostic.clone())
}

#[allow(clippy::too_many_arguments)]
/// Explicit invocation ownership, independent of optional history and observers.
/// Compatibility entry points above intentionally pass no accounting service.
pub fn spawn_detached_workflow_accounted(
    deps: &DetachedDeps,
    task: TaskId,
    input: String,
    graph: Arc<WorkflowGraph>,
    run_id: String,
    token: CancellationToken,
    seed: HashMap<String, (String, bool, Option<bridge_core::orch::UsageSnapshot>)>,
    mut ctx: WorkflowRunContext,
    hub: Arc<TaskProgressHub>,
    prompt_dispatch: Option<PromptDispatchBarrier>,
    terminal_barrier: Option<TerminalSummaryBarrier>,
    authority: Option<bridge_workflow::admission::AdmittedWorkflowRunV1>,
    structured_seed: Option<StructuredWorkflowSeedV1>,
    accounting: Option<WorkflowAccountingInvocationV1>,
) -> tokio::task::JoinHandle<bool> {
    if ctx.make_rich_sink.is_none() {
        if let Some(barrier) = terminal_barrier.as_ref() {
            ctx.make_rich_sink = Some(barrier.rich_sink_factory());
        }
    }
    let deps = deps.clone();
    tokio::spawn(async move {
        let harvest_audit_store: Arc<dyn bridge_core::harvest::HarvestAuditStore> = Arc::new(
            bridge_core::task_store::TaskStoreHarvestAuditStore::new(deps.task_store.clone()),
        );
        ctx.harvest_audit_store = harvest_audit_store;
        let mut fin = Finalizer {
            store: deps.task_store.clone(),
            task: task.clone(),
            cancels: deps.workflow_cancels.clone(),
            progress_hubs: deps.progress_hubs.clone(),
            hub: hub.clone(),
            terminal_barrier: terminal_barrier.clone(),
            done: false,
        };
        let executor = match &deps.executor {
            Some(e) => e.clone(),
            None => {
                // No executor wired: finalize Failed via the sequenced path (the hub was
                // inserted before spawn, so publish + clean it up).
                let _ = finalize_detached_with_barrier(
                    &deps.task_store,
                    &deps.progress_hubs,
                    &task,
                    bridge_core::task_store::TaskRecordStatus::Failed,
                    None,
                    Some("no executor wired"),
                    Some(&hub),
                    terminal_barrier.as_ref(),
                    "not_needed",
                )
                .await;
                fin.done = true;
                deps.workflow_cancels.lock().await.remove(&task);
                return false;
            }
        };
        let op = match OperationId::parse(format!("op-{}", task.as_str())) {
            Ok(op) => op,
            Err(_) => {
                let _ = finalize_detached_with_barrier(
                    &deps.task_store,
                    &deps.progress_hubs,
                    &task,
                    bridge_core::task_store::TaskRecordStatus::Failed,
                    None,
                    Some("bad operation id"),
                    Some(&hub),
                    terminal_barrier.as_ref(),
                    "not_needed",
                )
                .await;
                fin.done = true;
                deps.workflow_cancels.lock().await.remove(&task);
                return false;
            }
        };
        let diagnostic_factory =
            match bridge_core::diagnostics::TaskJournalDiagnosticObserverFactory::new(
                deps.task_store.clone(),
                task.clone(),
                op.clone(),
            )
            .await
            {
                Ok(factory) => factory,
                Err(_) => {
                    let _ = finalize_detached_with_barrier(
                        &deps.task_store,
                        &deps.progress_hubs,
                        &task,
                        bridge_core::task_store::TaskRecordStatus::Failed,
                        None,
                        Some("diagnostic observer factory failed"),
                        Some(&hub),
                        terminal_barrier.as_ref(),
                        "not_needed",
                    )
                    .await;
                    fin.done = true;
                    deps.workflow_cancels.lock().await.remove(&task);
                    return false;
                }
            };
        let diagnostic_factory: Arc<dyn bridge_core::ports::DiagnosticObserverFactory> =
            Arc::new(diagnostic_factory);
        let policy_trigger_barrier: Option<PolicyTriggerBarrier> = authority
            .as_ref()
            .filter(|authority| {
                matches!(
                    authority.run_spec.ledger_admission,
                    bridge_core::execution_policy::LedgerAdmissionV1::DurablePrimaryTaskStore
                )
            })
            .map(|_| {
                let store = deps.task_store.clone();
                let task = task.clone();
                let operation = op.clone();
                Arc::new(move |checkpoint: bridge_workflow::executor::PolicyTriggerCheckpointV1| {
                    let store = store.clone();
                    let task = task.clone();
                    let operation = operation.clone();
                    Box::pin(async move {
                        match store
                            .put_node_checkpoint_sequenced_v2(
                                &task,
                                &checkpoint.node,
                                &operation,
                                &checkpoint.output,
                                checkpoint.ok,
                                now_ms(),
                                checkpoint.usage.as_ref(),
                                &checkpoint.terminal_json,
                                Some(&checkpoint.policy_trigger_json),
                            )
                            .await
                        {
                            Ok(_) => bridge_workflow::fanout::PolicyTriggerBarrierResultV1::ServedPrimaryCommitted,
                            Err(_) => bridge_workflow::fanout::PolicyTriggerBarrierResultV1::PrimaryFailed,
                        }
                    }) as std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = bridge_workflow::fanout::PolicyTriggerBarrierResultV1,
                                > + Send,
                        >,
                    >
                }) as PolicyTriggerBarrier
            });
        let durable: Arc<dyn RichEventSinkFactory> = Arc::new(DetachedRichSinkFactory {
            store: deps.task_store.clone(),
            task: task.clone(),
            op,
            hub: hub.clone(),
        });
        ctx.make_rich_sink = Some(match ctx.make_rich_sink.take() {
            Some(attempt) => Arc::new(DetachedCompositeRichSinkFactory { durable, attempt }),
            None => durable,
        });
        // M4 Slice 3a: the detached runner is the authoritative owner of every workflow
        // turn it emits. Overwrite any caller-supplied (or missing) task_id so detached /
        // batch / resume turn_log rows are always linked to the real task, never NULL or a
        // stale value. This is the central safety boundary; caller-side fixes are defense in
        // depth. Must sit after sink construction and before any turn can be emitted.
        ctx.task_id = Some(task.clone());
        // Kept in step with the task id: `TaskLiveness` finds this run's turns under it.
        ctx.observer_key = Some(task.as_str().to_owned());
        let drain_cancel = token.clone();
        let diagnostic_context = WorkflowDiagnosticContext::new(ctx, diagnostic_factory);
        let diagnostic_context = match prompt_dispatch {
            Some(barrier) => diagnostic_context.with_prompt_dispatch_barrier(barrier),
            None => diagnostic_context,
        };
        let diagnostic_context = match policy_trigger_barrier {
            Some(barrier) => diagnostic_context.with_policy_trigger_barrier(barrier),
            None => diagnostic_context,
        };
        // Structured seeds retain the checked recovery composition. Fresh
        // admitted chains use the same candidate executor without recovery seeds.
        let restore_candidates = authority.as_ref().is_some_and(|authority| {
            structured_seed.as_ref().is_some_and(|seed| {
                authority
                    .run_spec
                    .fallback_chains
                    .as_ref()
                    .is_some_and(|chains| chains.keys().any(|node| !seed.nodes.contains_key(node)))
            })
        });
        let fresh_candidates = structured_seed.is_none()
            && authority.as_ref().is_some_and(|authority| {
                authority
                    .run_spec
                    .fallback_chains
                    .as_ref()
                    .is_some_and(|chains| !chains.is_empty())
            });
        let mut authority = authority;
        let executor = if fresh_candidates {
            match validate_fresh_candidates(
                &deps,
                &task,
                authority.as_ref().unwrap(),
                accounting.as_ref(),
            )
            .await
            {
                Ok(()) => executor,
                Err(error) => {
                    let _ = finalize_detached_with_barrier(
                        &deps.task_store,
                        &deps.progress_hubs,
                        &task,
                        bridge_core::task_store::TaskRecordStatus::Interrupted,
                        None,
                        Some(&format!("fresh candidate composition refused: {error:?}")),
                        Some(&hub),
                        terminal_barrier.as_ref(),
                        "not_needed",
                    )
                    .await;
                    fin.done = true;
                    deps.workflow_cancels.lock().await.remove(&task);
                    return false;
                }
            }
        } else if restore_candidates {
            let restored = async {
                let invocation = accounting
                    .as_ref()
                    .ok_or(BridgeError::InvalidStateTransition)?;
                let admission = deps
                    .workflow_admission
                    .clone()
                    .ok_or(BridgeError::InvalidStateTransition)?;
                let admitted = authority
                    .as_mut()
                    .ok_or(BridgeError::InvalidStateTransition)?;
                let locator = deps
                    .task_store
                    .get_attempt_locator(&task)
                    .await?
                    .ok_or(BridgeError::InvalidStateTransition)?;
                // Change only the invocation owner after the consumer's atomic
                // lineage claim. Retain controls, identities, chains and scope.
                Arc::make_mut(&mut admitted.run_spec).attempt_id = locator.identity.attempt_id;
                executor
                    .with_restored_fallback_v1(
                        admission,
                        admitted.clone(),
                        deps.task_store.clone(),
                        task.clone(),
                        invocation,
                        rehydrate_checked_candidate_rejection,
                    )
                    .await
            }
            .await;
            match restored {
                Ok(executor) => Arc::new(executor),
                Err(error) => {
                    let _ = finalize_detached_with_barrier(
                        &deps.task_store,
                        &deps.progress_hubs,
                        &task,
                        bridge_core::task_store::TaskRecordStatus::Interrupted,
                        None,
                        Some(&format!(
                            "not resumable: restored candidate composition refused: {error:?}"
                        )),
                        Some(&hub),
                        terminal_barrier.as_ref(),
                        "not_needed",
                    )
                    .await;
                    fin.done = true;
                    deps.workflow_cancels.lock().await.remove(&task);
                    return false;
                }
            }
        } else {
            executor
        };
        let diagnostic_context = match authority {
            Some(authority) => match diagnostic_context.with_admitted_workflow_run(authority) {
                Ok(context) => context,
                Err(error) => {
                    tracing::warn!(task = task.as_str(), error = ?error, "frozen workflow authority refused before execution");
                    let _ = finalize_detached_with_barrier(
                        &deps.task_store,
                        &deps.progress_hubs,
                        &task,
                        bridge_core::task_store::TaskRecordStatus::Failed,
                        None,
                        Some("frozen workflow authority refused"),
                        Some(&hub),
                        terminal_barrier.as_ref(),
                        "not_needed",
                    )
                    .await;
                    fin.done = true;
                    deps.workflow_cancels.lock().await.remove(&task);
                    return false;
                }
            },
            None => diagnostic_context,
        };
        let diagnostic_context = match accounting {
            Some(invocation) => diagnostic_context.with_accounting(invocation),
            None => diagnostic_context,
        };
        let stream = executor.run_from_with_accounting_failures(
            graph,
            input,
            run_id,
            token,
            seed,
            structured_seed,
            diagnostic_context,
        );
        // The DetachedProgressSink OWNS the sequenced terminal write: on a clean drain it
        // has already written `set_terminal_sequenced` AND published the Terminal frame.
        let mut sink =
            DetachedProgressSink::new(deps.task_store.clone(), task.clone(), hub.clone())
                .with_terminal_barrier(terminal_barrier.clone());
        let drained = drain_accounted_workflow(stream, &mut sink, drain_cancel).await;
        let observed_cleanup = sink
            .cleanup_observation
            .map(|(disposition, _)| disposition.as_str())
            .unwrap_or("unknown");
        match drained {
            Ok(true) => {
                // Sink already committed+published the terminal. Do NOT write it again.
                // M1: flip the finalizer done flag BEFORE the hub-removal await so the
                // Finalizer's Drop can never clobber the committed terminal during the
                // .await suspension point below.
                fin.done = true;
                deps.progress_hubs.lock().await.remove(&task);
                deps.workflow_cancels.lock().await.remove(&task);
                true
            }
            Ok(false) => {
                // Drain ended with no terminal: finalize Failed via the sequenced path
                // (also removes the hub).
                let _ = finalize_detached_with_barrier(
                    &deps.task_store,
                    &deps.progress_hubs,
                    &task,
                    bridge_core::task_store::TaskRecordStatus::Failed,
                    None,
                    Some("workflow ended without terminal"),
                    Some(&hub),
                    terminal_barrier.as_ref(),
                    observed_cleanup,
                )
                .await;
                fin.done = true;
                deps.workflow_cancels.lock().await.remove(&task);
                false
            }
            Err(e) => {
                tracing::warn!(task = task.as_str(), error = ?e, "drain_workflow sink error; marking task Failed");
                let _ = finalize_detached_with_barrier(
                    &deps.task_store,
                    &deps.progress_hubs,
                    &task,
                    bridge_core::task_store::TaskRecordStatus::Failed,
                    None,
                    Some(&format!("{e:?}")),
                    Some(&hub),
                    terminal_barrier.as_ref(),
                    observed_cleanup,
                )
                .await;
                fin.done = true;
                deps.workflow_cancels.lock().await.remove(&task);
                false
            }
        }
    })
}

/// Test-only seam: spawn the runner with a fresh token and an empty seed.
/// Resolves the graph from the deps' `workflows` map (the graph must already be
/// registered). `run_id` is set to the task id (matching the fresh-submit path).
#[doc(hidden)]
pub async fn spawn_detached_workflow_for_test(
    deps: &DetachedDeps,
    task: TaskId,
    text_parts: Vec<String>,
    wf_id: bridge_core::ids::WorkflowId,
) -> tokio::task::JoinHandle<bool> {
    let token = CancellationToken::new();
    let graph = deps
        .workflows
        .get(&wf_id)
        .cloned()
        .expect("workflow must be registered in the test server");
    let input = text_parts.join("\n");
    let run_id = task.as_str().to_string();
    // Mirror the real callers: insert the hub BEFORE spawning.
    let hub = Arc::new(TaskProgressHub::new());
    deps.progress_hubs
        .lock()
        .await
        .insert(task.clone(), hub.clone());
    spawn_detached_workflow(
        deps,
        task,
        input,
        graph,
        run_id,
        token,
        HashMap::new(),
        WorkflowRunContext {
            observer: deps.observer.clone(),
            ..WorkflowRunContext::default()
        },
        hub,
    )
}

/// Test-only seam that takes an explicit token (so a cancel test can fire it).
/// Resolves the graph from the deps' `workflows` map (the graph must already be
/// registered). `run_id` is set to the task id (matching the fresh-submit path).
#[doc(hidden)]
pub async fn spawn_detached_workflow_with_token_for_test(
    deps: &DetachedDeps,
    task: TaskId,
    text_parts: Vec<String>,
    wf_id: bridge_core::ids::WorkflowId,
    token: CancellationToken,
) -> tokio::task::JoinHandle<bool> {
    let graph = deps
        .workflows
        .get(&wf_id)
        .cloned()
        .expect("workflow must be registered in the test server");
    let input = text_parts.join("\n");
    let run_id = task.as_str().to_string();
    // Mirror the real callers: insert the hub BEFORE spawning.
    let hub = Arc::new(TaskProgressHub::new());
    deps.progress_hubs
        .lock()
        .await
        .insert(task.clone(), hub.clone());
    spawn_detached_workflow(
        deps,
        task,
        input,
        graph,
        run_id,
        token,
        HashMap::new(),
        WorkflowRunContext {
            observer: deps.observer.clone(),
            ..WorkflowRunContext::default()
        },
        hub,
    )
}

pub const LEGACY_SNAPSHOT_VERSION: u16 = 1;
pub const SUPPORTED_SNAPSHOT_VERSION: u16 = bridge_workflow::run_spec::WORKFLOW_SNAPSHOT_V2;

/// The persisted workflow-spec snapshot envelope (mirrors the `{"v":1,"graph":...}`
/// written at detached-submit time — see the `RouteTarget::Workflow` arm of
/// `unary_message`). The `v` field is the forward-compat door: an unknown version
/// fails to match `SUPPORTED_SNAPSHOT_VERSION` in the resume routine and the task is
/// marked `Interrupted` rather than mis-deserialized. `graph` deserializes into the
/// exact `WorkflowGraph` that was running at submit time (NOT the live on-disk spec,
/// which may have changed since).
#[derive(serde::Deserialize)]
pub struct WorkflowSpecEnvelope {
    v: u16,
    graph: bridge_workflow::graph::WorkflowGraph,
}

#[derive(serde::Deserialize)]
struct WorkflowSpecVersion {
    v: u16,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the public decoded-snapshot ownership shape is stable and avoids an extra allocation"
)]
#[derive(Clone, Debug, PartialEq)]
pub enum DecodedWorkflowSpec {
    LegacyV1(bridge_workflow::graph::WorkflowGraph),
    BoundV2(bridge_workflow::run_spec::WorkflowRunSpecV1),
}

impl DecodedWorkflowSpec {
    pub fn graph(&self) -> &bridge_workflow::graph::WorkflowGraph {
        match self {
            Self::LegacyV1(graph) => graph,
            Self::BoundV2(run_spec) => &run_spec.graph,
        }
    }

    pub fn into_parts(
        self,
    ) -> (
        bridge_workflow::graph::WorkflowGraph,
        Option<bridge_workflow::run_spec::WorkflowRunSpecV1>,
    ) {
        match self {
            Self::LegacyV1(graph) => (graph, None),
            Self::BoundV2(run_spec) => (run_spec.graph.clone(), Some(run_spec)),
        }
    }
}

/// Serialize the legacy persisted workflow-spec snapshot envelope (`{"v":1,"graph":…}`).
///
/// This is the SINGLE construction site for that snapshot: BOTH detached-submit surfaces
/// — [`crate::Coordinator::run_workflow`] and the A2A `unary_message` `RouteTarget::Workflow` arm —
/// call this, so the persisted shape can never drift between the two adapters (it round-trips through
/// [`WorkflowSpecEnvelope`] in [`resume_working_tasks`]). The previous A2A path hardcoded `"v": 1`,
/// which would have silently diverged from the Coordinator on a version bump; routing both through
/// this helper closes that gap.
pub fn encode_workflow_spec(graph: &bridge_workflow::graph::WorkflowGraph) -> String {
    serde_json::json!({ "v": LEGACY_SNAPSHOT_VERSION, "graph": graph }).to_string()
}

pub fn encode_workflow_run_spec(
    run_spec: &bridge_workflow::run_spec::WorkflowRunSpecV1,
) -> Result<String, bridge_core::error::BridgeError> {
    String::from_utf8(
        run_spec
            .encode_snapshot_v2()
            .map_err(|_| bridge_core::error::BridgeError::StoreFailure)?,
    )
    .map_err(|_| bridge_core::error::BridgeError::StoreFailure)
}

pub fn decode_workflow_spec(
    spec_json: &str,
) -> Result<DecodedWorkflowSpec, bridge_core::error::BridgeError> {
    let version: WorkflowSpecVersion = serde_json::from_str(spec_json)
        .map_err(|_| bridge_core::error::BridgeError::StoreFailure)?;
    match version.v {
        LEGACY_SNAPSHOT_VERSION => {
            let envelope: WorkflowSpecEnvelope = serde_json::from_str(spec_json)
                .map_err(|_| bridge_core::error::BridgeError::StoreFailure)?;
            if envelope.v != LEGACY_SNAPSHOT_VERSION {
                return Err(bridge_core::error::BridgeError::StoreFailure);
            }
            Ok(DecodedWorkflowSpec::LegacyV1(envelope.graph))
        }
        SUPPORTED_SNAPSHOT_VERSION => Ok(DecodedWorkflowSpec::BoundV2(
            bridge_workflow::run_spec::WorkflowRunSpecV1::decode_snapshot_v2(spec_json.as_bytes())
                .map_err(|_| bridge_core::error::BridgeError::StoreFailure)?,
        )),
        _ => Err(bridge_core::error::BridgeError::StoreFailure),
    }
}

pub fn workflow_spec_node_ids(
    spec_json: &str,
) -> Result<std::collections::BTreeSet<bridge_core::ids::NodeId>, bridge_core::error::BridgeError> {
    let decoded = decode_workflow_spec(spec_json)?;
    let mut ids = std::collections::BTreeSet::new();
    for node in &decoded.graph().nodes {
        // A node id that fails the strict grammar means the STORED snapshot is corrupt
        // (not a client error) — classify as StoreFailure, consistent with the JSON/version
        // failures above (and so a route surfaces it as 500, not 400).
        ids.insert(
            bridge_core::ids::NodeId::parse(node.id.as_str())
                .map_err(|_| bridge_core::error::BridgeError::StoreFailure)?,
        );
    }
    Ok(ids)
}

async fn settle_terminal_evidence(
    deps: &DetachedDeps,
    task: &TaskId,
    attempt_id: &bridge_core::ids::AttemptId,
    terminal: &bridge_core::workflow_history::AttemptTerminal,
) -> bool {
    use bridge_core::workflow_history::{LedgerUnavailableReason as R, TerminalWrite};

    let (summary_ready, unavailable) = match &deps.workflow_history {
        Some(Ok(history)) => match history.terminalize(attempt_id, terminal).await {
            Ok(TerminalWrite::Applied) | Ok(TerminalWrite::Replayed) => (true, None),
            Ok(TerminalWrite::Conflict) => (false, Some(R::Collision)),
            Err(error) => (false, Some(error.reason)),
        },
        Some(Err(reason)) => (false, Some(*reason)),
        None => (false, Some(R::Open)),
    };

    let marker_ready = if let Some(reason) = unavailable {
        deps.observer.record_workflow(
            &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason },
        );
        match deps
            .task_store
            .mark_attempt_telemetry_unavailable(task, attempt_id, reason)
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    task = task.as_str(),
                    error = ?error,
                    "terminal telemetry marker persistence failed"
                );
                false
            }
        }
    } else {
        false
    };

    summary_ready || marker_ready
}

async fn settle_pending_terminal_projection(
    deps: &DetachedDeps,
    pending: &bridge_core::task_store::PendingTerminalProjection,
) -> bool {
    let locator_matches = matches!(
        deps.task_store.get_attempt_locator(&pending.task.id).await,
        Ok(Some(locator))
            if locator.belongs_to(&pending.task.id)
                && locator.identity.attempt_id == pending.attempt_id
    );
    if !locator_matches {
        tracing::warn!(
            task = pending.task.id.as_str(),
            attempt = pending.attempt_id.as_str(),
            "pending terminal projection has no matching exact attempt locator"
        );
        return false;
    }

    if !settle_terminal_evidence(
        deps,
        &pending.task.id,
        &pending.attempt_id,
        &pending.terminal,
    )
    .await
    {
        return false;
    }
    match deps
        .task_store
        .mark_terminal_projection_ready(&pending.task.id, &pending.attempt_id)
        .await
    {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                task = pending.task.id.as_str(),
                error = ?error,
                "pending terminal projection publication failed"
            );
            false
        }
    }
}

/// Reconcile terminal rows whose public projection was withheld by a crash or
/// ambiguous finalization result. This runs before any active-attempt sweep.
pub async fn reconcile_pending_terminal_projections(deps: &DetachedDeps) -> bool {
    let pending = match deps.task_store.pending_terminal_projections().await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(error = ?error, "pending terminal projection scan failed");
            return false;
        }
    };
    let mut complete = true;
    for row in pending {
        if !settle_pending_terminal_projection(deps, &row).await {
            complete = false;
        }
    }
    complete
}

/// Reconcile durable terminal checkpoints before the boot-wide active-summary
/// interruption sweep. This preserves the existing attempt's actual terminal
/// outcome and never mints a provider attempt for already-finished work.
/// Returns false when any checkpoint-bearing attempt could not be settled, in
/// which case the caller must not run the global active-attempt interruption.
pub async fn reconcile_terminal_checkpoints(deps: &DetachedDeps) -> bool {
    use bridge_core::task_store::TaskRecordStatus;
    use bridge_core::workflow_history::{AttemptTerminal, NodeCounts};

    let working = match deps.task_store.working_tasks().await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(error = ?error, "checkpoint reconciliation: working task scan failed");
            return false;
        }
    };
    let mut safe_to_interrupt = true;
    for record in working {
        let Some(spec_json) = record.workflow_spec_json.as_deref() else {
            continue;
        };
        let (graph, run_spec) = match decode_workflow_spec(spec_json) {
            Ok(DecodedWorkflowSpec::LegacyV1(graph)) => (graph, None),
            Ok(DecodedWorkflowSpec::BoundV2(run_spec)) => (run_spec.graph.clone(), Some(run_spec)),
            Err(_) => continue,
        };
        let Some(terminal_node) = graph.terminal() else {
            continue;
        };
        let checkpoints = match deps.task_store.node_checkpoints(&record.id).await {
            Ok(checkpoints) => checkpoints,
            Err(error) => {
                tracing::warn!(
                    task = record.id.as_str(),
                    error = ?error,
                    "checkpoint reconciliation: checkpoint read failed"
                );
                // Candidate evidence read failures remain consumer refusals after
                // the prior-attempt sweep, as before completed recovery activation.
                if run_spec
                    .as_ref()
                    .is_none_or(|spec| spec.fallback_chains.is_none())
                {
                    safe_to_interrupt = false;
                }
                continue;
            }
        };
        if let Some(spec) = run_spec
            .as_ref()
            .filter(|spec| spec.fallback_chains.is_some())
        {
            let checked = classify_workflow_candidates(deps, &record.id, spec, &checkpoints).await;
            tracing::warn!(
                task = record.id.as_str(),
                classification = ?checked.as_ref().map(|(classification, _)| classification),
                "checkpoint reconciliation: candidate classification"
            );
            if !matches!(checked, Ok((WorkflowCandidateRecovery::Completed, _))) {
                // Preserve attempt-first ordering for invalid or unfinished chains:
                // the boot sweep settles the prior attempt before consumer refusal.
                continue;
            }
            // A checked completed candidate is ordinary node completion. The exact
            // prior attempt still owns terminal settlement through the barriers below.
        }
        let Some((_, output, ok, _)) = checkpoints
            .iter()
            .find(|(node, _, _, _)| node.as_str() == terminal_node.id.as_str())
        else {
            continue;
        };
        let (
            workflow_outcome,
            node_counts,
            prompt_acceptance,
            cleanup_disposition,
            policy_trigger_json,
        ) = if let Some(run_spec) = run_spec.as_ref() {
            let terminal_evidence = match deps.task_store.node_terminal_evidence(&record.id).await {
                Ok(evidence)
                    if evidence.len() == checkpoints.len()
                        && evidence.len() == graph.nodes.len() =>
                {
                    evidence
                }
                Ok(_) => {
                    tracing::warn!(
                        task = record.id.as_str(),
                        "checkpoint reconciliation: incomplete V2 terminal map"
                    );
                    safe_to_interrupt = false;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        task = record.id.as_str(),
                        error = ?error,
                        "checkpoint reconciliation: V2 terminal evidence read failed"
                    );
                    safe_to_interrupt = false;
                    continue;
                }
            };
            let mut terminals = std::collections::BTreeMap::new();
            let mut valid = true;
            for evidence in terminal_evidence {
                let terminal = match bridge_core::execution_policy::NodeTerminalV1::decode_canonical(
                    evidence.terminal_json.as_bytes(),
                ) {
                    Ok(terminal) => terminal,
                    Err(_) => {
                        valid = false;
                        break;
                    }
                };
                let checkpoint_ok = checkpoints
                    .iter()
                    .find(|(node, ..)| node == &evidence.node)
                    .map(|(_, _, checkpoint_ok, _)| *checkpoint_ok);
                if checkpoint_ok
                    != Some(matches!(
                        terminal.primary,
                        bridge_core::execution_policy::NodePrimaryDispositionV1::Completed
                    ))
                    || terminals.insert(evidence.node, terminal).is_some()
                {
                    valid = false;
                    break;
                }
            }
            if !valid || terminals.len() != graph.nodes.len() {
                tracing::warn!(
                    task = record.id.as_str(),
                    "checkpoint reconciliation: corrupt V2 terminal map"
                );
                safe_to_interrupt = false;
                continue;
            }
            let task_evidence = match deps.task_store.workflow_task_evidence(&record.id).await {
                Ok(evidence) => evidence,
                Err(error) => {
                    tracing::warn!(
                        task = record.id.as_str(),
                        error = ?error,
                        "checkpoint reconciliation: V2 task evidence read failed"
                    );
                    safe_to_interrupt = false;
                    continue;
                }
            };
            if task_evidence.workflow_outcome.is_some() {
                tracing::warn!(
                    task = record.id.as_str(),
                    "checkpoint reconciliation: V2 terminal projection already pending"
                );
                safe_to_interrupt = false;
                continue;
            }
            let mut ordered_nodes: Vec<_> = graph.nodes.iter().collect();
            ordered_nodes.sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));
            let node_refs: std::collections::BTreeMap<_, _> = ordered_nodes
                .into_iter()
                .zip(&run_spec.node_execution_identities)
                .map(|(node, identity)| (node.id.clone(), identity.node.clone()))
                .collect();
            let policy_trigger_json = task_evidence.policy_trigger_json;
            let valid_trigger = match policy_trigger_json.as_deref() {
                Some(encoded) => bridge_core::execution_policy::PolicyTriggerV1::decode_canonical(
                    encoded.as_bytes(),
                )
                .ok()
                .is_some_and(|trigger| {
                    let mut controller = bridge_workflow::fanout::FanOutControllerV1::new(
                        run_spec.controls.fan_out.clone(),
                    );
                    controller
                        .restore_committed_trigger(
                            &run_spec.attempt_id,
                            trigger,
                            &terminals,
                            &node_refs,
                        )
                        .is_ok()
                }),
                None => terminals
                    .values()
                    .all(|terminal| terminal.policy_trigger_id.is_none()),
            };
            if !valid_trigger {
                tracing::warn!(
                    task = record.id.as_str(),
                    "checkpoint reconciliation: corrupt V2 policy trigger evidence"
                );
                safe_to_interrupt = false;
                continue;
            }
            let Some(terminal_node_evidence) = terminals.get(&terminal_node.id) else {
                safe_to_interrupt = false;
                continue;
            };
            let outcome = match terminal_node_evidence.primary {
                bridge_core::execution_policy::NodePrimaryDispositionV1::Completed
                    if terminal_node_evidence.degraded_ancestry =>
                {
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded
                }
                bridge_core::execution_policy::NodePrimaryDispositionV1::Completed => {
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
                }
                bridge_core::execution_policy::NodePrimaryDispositionV1::CanceledWorkflow
                | bridge_core::execution_policy::NodePrimaryDispositionV1::CanceledPolicy
                | bridge_core::execution_policy::NodePrimaryDispositionV1::CanceledNode => {
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled
                }
                _ => bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed,
            };
            let counts = match structured_node_counts_v1(terminals.values()) {
                Ok(counts) => counts,
                Err(error) => {
                    tracing::warn!(
                        task = record.id.as_str(),
                        error = ?error,
                        "checkpoint reconciliation: V2 node counts invalid"
                    );
                    safe_to_interrupt = false;
                    continue;
                }
            };
            let prompt_acceptance = if terminals
                .values()
                .any(|terminal| terminal.prompt_may_have_been_accepted)
            {
                "dispatch_uncertain"
            } else {
                "unknown"
            };
            let cleanup_disposition = if terminals.values().any(|terminal| {
                terminal.cleanup.disposition
                    == bridge_core::execution_policy::NodeCleanupDispositionV1::Failed
            }) {
                "failed"
            } else if terminals.values().any(|terminal| {
                terminal.cleanup.disposition
                    == bridge_core::execution_policy::NodeCleanupDispositionV1::UnknownLegacy
            }) {
                "unknown"
            } else {
                "complete"
            };
            (
                outcome,
                counts,
                prompt_acceptance,
                cleanup_disposition,
                policy_trigger_json,
            )
        } else {
            (
                if *ok {
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
                } else {
                    bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed
                },
                NodeCounts {
                    completed: u32::try_from(
                        checkpoints
                            .iter()
                            .filter(|(_, _, success, _)| *success)
                            .count(),
                    )
                    .unwrap_or(u32::MAX),
                    failed: u32::try_from(
                        checkpoints
                            .iter()
                            .filter(|(_, _, success, _)| !*success)
                            .count(),
                    )
                    .unwrap_or(u32::MAX),
                    ..NodeCounts::default()
                },
                "unknown",
                "unknown",
                None,
            )
        };
        let status = match workflow_outcome {
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
            | bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                TaskRecordStatus::Completed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed => {
                TaskRecordStatus::Failed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                TaskRecordStatus::Canceled
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                TaskRecordStatus::Interrupted
            }
        };
        let locator = match deps.task_store.get_attempt_locator(&record.id).await {
            Ok(Some(locator)) => locator,
            Ok(None) => {
                tracing::warn!(
                    task = record.id.as_str(),
                    "checkpoint reconciliation: missing exact attempt locator"
                );
                safe_to_interrupt = false;
                continue;
            }
            Err(error) => {
                tracing::warn!(
                    task = record.id.as_str(),
                    error = ?error,
                    "checkpoint reconciliation: locator read failed"
                );
                safe_to_interrupt = false;
                continue;
            }
        };
        // The pending write below compares the exact attempt. Bind the
        // locator to the scan generation before using it as that CAS key.
        if deps
            .task_store
            .recovery_fence()
            .is_some_and(|f| f.claimed(&record.id))
        {
            continue;
        }
        match deps.task_store.get(&record.id).await {
            Ok(Some(current))
                if current.status == TaskRecordStatus::Working
                    && current.resume_attempts == record.resume_attempts => {}
            Err(_) => {
                safe_to_interrupt = false;
                continue;
            }
            _ => continue,
        }
        let completed_ms = record.last_artifact_ms.unwrap_or(record.updated_ms).max(1);
        let terminal = AttemptTerminal {
            completed_ms,
            work_ms: 0,
            end_to_end_ms: 0,
            queue_ms: 0,
            cancellation_ms: 0,
            cleanup_ms: 0,
            finalization_ms: 0,
            outcome: workflow_outcome.as_str().into(),
            terminal_reason: "terminal_checkpoint_recovered".into(),
            producer_terminal: "unknown".into(),
            final_message: "unknown".into(),
            process_liveness: "unknown".into(),
            terminal_evidence_capability: "unsupported".into(),
            terminal_evidence_version: "none".into(),
            terminal_evidence_source: "none".into(),
            terminal_evidence_complete: false,
            terminal_evidence_counts: Default::default(),
            degraded: true,
            prompt_acceptance: prompt_acceptance.into(),
            cleanup_disposition: cleanup_disposition.into(),
            node_counts,
            policy_trigger_json,
            phase_durations: Vec::new(),
            telemetry_complete: false,
            monotonic_clock: false,
        };
        let operation_id = match OperationId::parse(format!("op-{}", record.id.as_str())) {
            Ok(operation_id) => operation_id,
            Err(error) => {
                tracing::warn!(
                    task = record.id.as_str(),
                    error = ?error,
                    "checkpoint reconciliation: operation identity failed"
                );
                safe_to_interrupt = false;
                continue;
            }
        };
        let (result, error) = if status == TaskRecordStatus::Completed {
            (Some(output.as_str()), None)
        } else if status == TaskRecordStatus::Canceled {
            (None, None)
        } else {
            (None, Some(output.as_str()))
        };
        // Persist the hidden primary terminal intent before settling optional
        // summary evidence. Whether this call succeeds or returns an ambiguous
        // error, the exact pending read below is the authority for proceeding.
        let primary = deps
            .task_store
            .set_terminal_sequenced_pending(
                &record.id,
                &operation_id,
                status,
                result,
                error,
                completed_ms,
                &locator.identity.attempt_id,
                &terminal,
            )
            .await;
        let pending = match deps
            .task_store
            .pending_terminal_projection(&record.id)
            .await
        {
            Ok(Some(pending))
                if pending.task.id == record.id
                    && pending.task.status == status
                    && pending.task.result.as_deref() == result
                    && pending.task.error.as_deref() == error
                    && locator.belongs_to(&pending.task.id)
                    && pending.attempt_id == locator.identity.attempt_id
                    && pending.terminal == terminal =>
            {
                pending
            }
            Ok(_) => {
                tracing::warn!(
                    task = record.id.as_str(),
                    write_error = ?primary.err(),
                    "checkpoint reconciliation: primary terminal projection unavailable"
                );
                safe_to_interrupt = false;
                continue;
            }
            Err(error) => {
                tracing::warn!(
                    task = record.id.as_str(),
                    error = ?error,
                    write_error = ?primary.err(),
                    "checkpoint reconciliation: pending terminal read failed"
                );
                safe_to_interrupt = false;
                continue;
            }
        };
        if !settle_pending_terminal_projection(deps, &pending).await {
            safe_to_interrupt = false;
        }
    }
    safe_to_interrupt
}

/// Checked completions seed recovery; checked continuations still require resumed
/// ownership, live revalidation and an exclusive Preparing CAS before effects.
#[derive(Debug)]
enum WorkflowCandidateRecovery {
    Completed,
    Continuation,
    Mixed,
}
async fn classify_workflow_candidates(
    deps: &DetachedDeps,
    task: &TaskId,
    run_spec: &bridge_workflow::run_spec::WorkflowRunSpecV1,
    checkpoints: &[(
        NodeId,
        String,
        bool,
        Option<bridge_core::orch::UsageSnapshot>,
    )],
) -> Result<(WorkflowCandidateRecovery, StructuredWorkflowSeedV1), &'static str> {
    use bridge_core::execution_policy::NodePrimaryDispositionV1;
    use bridge_core::fallback_runtime::{CandidateRecoveryV1, FrozenFallbackInvocationV1};

    run_spec
        .validate()
        .map_err(|_| "not resumable: candidate frozen authority refused")?;
    let admission = deps
        .workflow_admission
        .as_ref()
        .ok_or("not resumable: candidate frozen admission unavailable")?;
    // bind_local_chains preserves an existing map when no source is eligible.
    // Rebuild the unchained authority first so that refusal cannot retain stale chains.
    let unchained = bridge_workflow::run_spec::WorkflowRunSpecV1::build(
        run_spec.attempt_id.clone(),
        run_spec.graph.clone(),
        run_spec.controls.clone(),
        run_spec.requested_session_cwd.clone(),
        run_spec.node_execution_identities.clone(),
        run_spec.ledger_admission.clone(),
    )
    .map_err(|_| "not resumable: candidate frozen authority refused")?;
    let admitted = admission
        .restore(unchained)
        .map_err(|_| "not resumable: candidate frozen authority refused")?;
    let chains = run_spec
        .fallback_chains
        .as_ref()
        .ok_or("not resumable: candidate frozen chains missing")?;
    // Reuse admission's effect-free source binding, including effective model,
    // command, MCP and checkout posture. No target resolution or preparation.
    for (node, declarations) in chains {
        let rebound = admission
            .bind_local_chains(admitted.clone(), declarations)
            .map_err(|_| "not resumable: candidate source authority drift")?;
        if rebound
            .run_spec
            .fallback_chains
            .as_ref()
            .and_then(|map| map.get(node))
            != Some(declarations)
        {
            return Err("not resumable: candidate source authority drift");
        }
    }
    let seed = load_structured_resume_seed(deps, task, checkpoints).await?;
    for (node, checkpoint) in &seed.nodes {
        let graph_node = run_spec
            .graph
            .nodes
            .iter()
            .find(|entry| entry.id == *node)
            .ok_or("not resumable: candidate checkpoint references unknown node")?;
        if graph_node
            .inputs
            .iter()
            .any(|input| !seed.nodes.contains_key(input))
        {
            return Err("not resumable: candidate checkpoints are not closed under inputs");
        }
        if checkpoint.ok != (checkpoint.terminal.primary == NodePrimaryDispositionV1::Completed) {
            return Err("not resumable: candidate checkpoint disposition mismatch");
        }
    }
    // A lineage must exist even for missing/empty progress. Never consume a slot
    // merely to discover whether a snapshot can be recovered.
    deps.task_store
        .get_attempt_locator(task)
        .await
        .map_err(|_| "not resumable: candidate lineage unavailable")?
        .ok_or("not resumable: candidate lineage missing")?;
    let mut completed = false;
    let mut continuation = false;
    for node in &run_spec.graph.nodes {
        let progress = deps
            .task_store
            .candidate_progress_v1(task, &node.id)
            .await
            .map_err(|_| "not resumable: candidate checked evidence unavailable")?;
        let Some(node_chains) = chains.get(&node.id) else {
            if progress.is_some() {
                return Err("not resumable: candidate progress without frozen authority");
            }
            continue;
        };
        let progress = progress.ok_or("not resumable: candidate progress missing")?;
        let source = node_chains
            .first()
            .ok_or("not resumable: candidate frozen chains empty")?
            .source
            .clone();
        let frozen = FrozenFallbackInvocationV1::freeze(node_chains.clone(), source)
            .ok_or("not resumable: candidate scope unavailable")?;
        let (_, recovery) = frozen
            .restore(&progress, |candidate| {
                // restore selects only from the frozen chain. This comparison is
                // not a grant: live successor revalidation and exclusive Preparing
                // publication remain mandatory before continuation is activated.
                if node_chains
                    .iter()
                    .any(|chain| chain.steps.contains(candidate))
                {
                    Ok(candidate.clone())
                } else {
                    Err(BridgeError::InvalidStateTransition)
                }
            })
            .map_err(|_| "not resumable: candidate state or frozen scope invalid")?;
        match recovery {
            CandidateRecoveryV1::Completed(output) => {
                let checkpoint = seed
                    .nodes
                    .get(&node.id)
                    .ok_or("not resumable: candidate completed checkpoint missing")?;
                if checkpoint.output != output.output
                    || checkpoint.ok != output.ok
                    || checkpoint.usage != output.usage
                {
                    return Err("not resumable: candidate completed checkpoint conflict");
                }
                completed = true;
            }
            CandidateRecoveryV1::Continue { .. } => {
                if seed.nodes.contains_key(&node.id) {
                    return Err("not resumable: candidate continuation checkpoint conflict");
                }
                continuation = true;
            }
        }
    }
    match (completed, continuation) {
        (true, false) => Ok((WorkflowCandidateRecovery::Completed, seed)),
        (false, true) => Ok((WorkflowCandidateRecovery::Continuation, seed)),
        (true, true) => Ok((WorkflowCandidateRecovery::Mixed, seed)),
        _ => Err("not resumable: candidate evidence missing"),
    }
}

/// Return checked seeds for completed and settled-successor recovery. Classification
/// grants no preparation permission; the accounted runner composes the restored seam.
pub(crate) async fn load_candidate_resume_seed(
    deps: &DetachedDeps,
    task: &TaskId,
    run_spec: &bridge_workflow::run_spec::WorkflowRunSpecV1,
    checkpoints: &[(
        NodeId,
        String,
        bool,
        Option<bridge_core::orch::UsageSnapshot>,
    )],
) -> Result<StructuredWorkflowSeedV1, &'static str> {
    classify_workflow_candidates(deps, task, run_spec, checkpoints)
        .await
        .map(|(_, seed)| seed)
}

/// Validate the same V2 checkpoint evidence for detached and batch recovery.
/// Refusals precede resume claims and preserve the prior attempt's evidence.
pub(crate) async fn load_structured_resume_seed(
    deps: &DetachedDeps,
    task: &TaskId,
    checkpoints: &[(
        NodeId,
        String,
        bool,
        Option<bridge_core::orch::UsageSnapshot>,
    )],
) -> Result<StructuredWorkflowSeedV1, &'static str> {
    let evidence = deps
        .task_store
        .node_terminal_evidence(task)
        .await
        .map_err(|error| {
            tracing::warn!(
                task = task.as_str(),
                ?error,
                "resume: V2 node terminal evidence read failed"
            );
            "not resumable: V2 node terminal evidence unavailable"
        })?;
    if evidence.len() != checkpoints.len() {
        return Err("not resumable: V2 checkpoint terminal set mismatch");
    }
    let mut nodes = std::collections::BTreeMap::new();
    for (node, output, ok, usage) in checkpoints {
        let evidence = evidence
            .iter()
            .find(|evidence| evidence.node == *node)
            .ok_or("not resumable: V2 checkpoint terminal missing")?;
        let terminal = bridge_core::execution_policy::NodeTerminalV1::decode_canonical(
            evidence.terminal_json.as_bytes(),
        )
        .map_err(|_| "not resumable: corrupt V2 node terminal")?;
        if nodes
            .insert(
                node.clone(),
                StructuredNodeSeedV1 {
                    output: output.clone(),
                    ok: *ok,
                    usage: usage.clone(),
                    terminal,
                },
            )
            .is_some()
        {
            return Err("not resumable: duplicate V2 checkpoint terminal");
        }
    }
    let task_evidence = deps
        .task_store
        .workflow_task_evidence(task)
        .await
        .map_err(|error| {
            tracing::warn!(
                task = task.as_str(),
                ?error,
                "resume: V2 task evidence read failed"
            );
            "not resumable: V2 task evidence unavailable"
        })?;
    if task_evidence.workflow_outcome.is_some() {
        return Err("not resumable: V2 terminal projection is already pending");
    }
    let policy_trigger = task_evidence
        .policy_trigger_json
        .map(|encoded| {
            bridge_core::execution_policy::PolicyTriggerV1::decode_canonical(encoded.as_bytes())
                .map_err(|_| "not resumable: corrupt V2 policy trigger")
        })
        .transpose()?;
    // A committed trigger crossed the commit-before-cancel barrier. A successor
    // cannot safely replay cancellation or derive new outcomes for unknown effects.
    if policy_trigger.is_some() {
        return Err("not resumable: committed V2 policy trigger");
    }
    Ok(StructuredWorkflowSeedV1 {
        nodes,
        policy_trigger,
    })
}

/// A pre-claim scan owns neither a hub nor a cancellation registration.
pub(crate) async fn finalize_recovery(
    store: &Arc<dyn TaskStore>,
    observed: &TaskRecord,
    status: TaskRecordStatus,
    result: Option<&str>,
    error: Option<&str>,
) -> Result<(), BridgeError> {
    let operation = bridge_core::ids::OperationId::parse(format!("op-{}", observed.id.as_str()))?;
    store
        .set_recovery_terminal(observed, &operation, status, result, error, now_ms())
        .await
        .map(|_| ())
}

/// Boot-time crash-resume scan (W3b Task 10a). Replaces the W3a behavior of sweeping
/// every `Working` row to `Interrupted`: instead, for each `Working` task this either
/// (a) **short-circuits** it to terminal if its terminal node already has a checkpoint
/// (the W3a §8 write-failure gap — the terminal output was produced but the row wasn't
/// flipped), (b) **resumes** it by re-running only the un-checkpointed nodes (seeding
/// `run_from` with the stored checkpoints, consuming one resume attempt), or
/// (c) marks it `Interrupted` if it cannot be resumed (no/unreadable snapshot, unknown
/// schema version, or the resume-attempt cap is exhausted — the poison-pill guard).
///
/// Resilience policy: a top-level `working_tasks()` failure logs and returns (the boot
/// scan is best-effort — a store that can't be read at boot must not abort `serve`).
/// A per-task store error logs and continues to the NEXT task, so one bad row never
/// aborts the whole scan.
///
/// Detachment: a resumed task is spawned via [`spawn_detached_workflow`] (no JoinHandle
/// is awaited here) and runs in the background, exactly like a fresh detached submit.
/// The cancel token is registered in `workflow_cancels` BEFORE the spawn so a
/// concurrent `tasks/cancel` arriving during resume can find and fire it.
pub async fn resume_one_working_task(deps: &DetachedDeps, wt: &TaskRecord, cap: u32) {
    resume_one_working_task_with_accounting(deps, wt, cap, None).await;
}

pub async fn resume_one_working_task_with_accounting(
    deps: &DetachedDeps,
    wt: &TaskRecord,
    cap: u32,
    accounting: Option<AccountingV1>,
) {
    let task = wt.id.clone();
    // A queued Working observation may outlive completion. The interruption
    // writer also guards completion racing with this read.
    match deps.task_store.get(&task).await {
        Ok(Some(current))
            if current.status == TaskRecordStatus::Working
                && current.resume_attempts == wt.resume_attempts => {}
        _ => return,
    }

    // (1) No snapshot → cannot reconstruct the graph that was running. Interrupt.
    let Some(spec_json) = wt.workflow_spec_json.as_deref() else {
        // Pre-spawn terminal (no hub inserted): finalize via the sequenced path
        // (hub: None) so terminal_seq is never NULL.
        if let Err(e) = finalize_recovery(
            &deps.task_store,
            wt,
            TaskRecordStatus::Interrupted,
            None,
            Some("not resumable: no workflow snapshot"),
        )
        .await
        {
            tracing::warn!(task = task.as_str(), error = ?e, "resume scan: set_terminal(Interrupted/no-snapshot) failed");
        } else {
            tracing::info!(
                task = task.as_str(),
                "resume scan: interrupted (no workflow snapshot)"
            );
        }
        return;
    };

    // (2) Parse the envelope. Unparseable JSON, an unknown `v`, or a `graph` that
    //     won't deserialize into a `WorkflowGraph` all mean "not resumable". The
    //     version check is the forward-compat door (unknown version → Interrupted,
    //     never a panic).
    let decoded = match decode_workflow_spec(spec_json) {
        Ok(decoded) => decoded,
        _ => {
            if let Err(e) = finalize_recovery(
                &deps.task_store,
                wt,
                TaskRecordStatus::Interrupted,
                None,
                Some("not resumable: unreadable workflow snapshot"),
            )
            .await
            {
                tracing::warn!(task = task.as_str(), error = ?e, "resume scan: set_terminal(Interrupted/unreadable) failed");
            } else {
                tracing::info!(
                    task = task.as_str(),
                    "resume scan: interrupted (unreadable workflow snapshot)"
                );
            }
            return;
        }
    };
    let (graph, frozen_run_spec) = decoded.into_parts();
    let is_v2 = frozen_run_spec.is_some();

    // (3) Load checkpoints → seed map keyed by node id: node_id → (output, ok, usage).
    let cps = match deps.task_store.node_checkpoints(&task).await {
        Ok(cps) => cps,
        Err(e) => {
            tracing::warn!(task = task.as_str(), error = ?e, "resume scan: node_checkpoints() failed; skipping task");
            if frozen_run_spec
                .as_ref()
                .is_some_and(|spec| spec.fallback_chains.is_some())
            {
                let _ = finalize_recovery(
                    &deps.task_store,
                    wt,
                    TaskRecordStatus::Interrupted,
                    None,
                    Some("not resumable: candidate checkpoints unavailable"),
                )
                .await;
            }
            return;
        }
    };
    let seed: std::collections::HashMap<
        String,
        (String, bool, Option<bridge_core::orch::UsageSnapshot>),
    > = cps
        .iter()
        .map(|(node, output, ok, usage)| {
            (
                node.as_str().to_string(),
                (output.clone(), *ok, usage.clone()),
            )
        })
        .collect();
    let structured_seed = if is_v2 {
        let checked = match frozen_run_spec
            .as_ref()
            .filter(|spec| spec.fallback_chains.is_some())
        {
            Some(spec) => load_candidate_resume_seed(deps, &task, spec, &cps).await,
            None => load_structured_resume_seed(deps, &task, &cps).await,
        };
        match checked {
            Ok(seed) => Some(seed),
            Err(reason) => {
                let _ = finalize_recovery(
                    &deps.task_store,
                    wt,
                    TaskRecordStatus::Interrupted,
                    None,
                    Some(reason),
                )
                .await;
                return;
            }
        }
    } else {
        None
    };

    // (4) A terminal checkpoint is owned exclusively by the attempt-first
    //     reconciliation pass. Reaching it here means that pass could not prove
    //     the exact attempt terminal, so neither resume nor primary terminal
    //     publication is safe. Leave the task Working for a later healthy boot.
    let terminal_id = match graph.terminal() {
        Some(n) => n.id.as_str().to_string(),
        None => {
            // A snapshot that validate()'d at submit time always has exactly one
            // terminal; a malformed snapshot with no terminal is not resumable.
            if let Err(e) = finalize_recovery(
                &deps.task_store,
                wt,
                TaskRecordStatus::Interrupted,
                None,
                Some("not resumable: workflow snapshot has no terminal node"),
            )
            .await
            {
                tracing::warn!(task = task.as_str(), error = ?e, "resume scan: set_terminal(Interrupted/no-terminal) failed");
            } else {
                tracing::info!(
                    task = task.as_str(),
                    "resume scan: interrupted (unreadable workflow snapshot)"
                );
            }
            return;
        }
    };
    if seed.contains_key(&terminal_id) {
        tracing::warn!(
            task = task.as_str(),
            "resume scan: terminal checkpoint left Working because attempt reconciliation did not complete"
        );
        return;
    }

    // (5) Validate all persisted launch inputs before consuming a resume slot.
    // The primary attempt locator is mandatory for every R2f0a served task: a
    // missing/corrupt lineage is interrupted rather than assigned an identity
    // that can be reused after another crash.
    let authority = match frozen_run_spec {
        Some(run_spec) => {
            let Some(admission) = deps.workflow_admission.as_ref() else {
                let _ = finalize_recovery(
                    &deps.task_store,
                    wt,
                    TaskRecordStatus::Interrupted,
                    None,
                    Some("not resumable: frozen workflow admission unavailable"),
                )
                .await;
                return;
            };
            match admission.restore(run_spec) {
                Ok(authority) => Some(authority),
                Err(error) => {
                    tracing::warn!(task = task.as_str(), error = ?error, "resume scan: frozen workflow authority refused");
                    let _ = finalize_recovery(
                        &deps.task_store,
                        wt,
                        TaskRecordStatus::Interrupted,
                        None,
                        Some("not resumable: frozen workflow authority refused"),
                    )
                    .await;
                    return;
                }
            }
        }
        None => None,
    };
    let persisted_request_cwd = authority
        .as_ref()
        .map(|authority| authority.run_spec.requested_session_cwd.clone());
    let legacy_cwd = authority
        .is_none()
        .then_some(wt.session_cwd.as_deref())
        .flatten();
    let ctx = match persisted_request_cwd
        .flatten()
        .map(Ok)
        .or_else(|| legacy_cwd.map(bridge_core::SessionCwd::parse))
    {
        Some(Ok(c)) => bridge_workflow::executor::WorkflowRunContext {
            session_cwd: Some(c),
            task_id: Some(task.clone()),
            make_rich_sink: None,
            observer: deps.observer.clone(),
            ..bridge_workflow::executor::WorkflowRunContext::default()
        },
        Some(Err(_)) => {
            let _ = finalize_recovery(
                &deps.task_store,
                wt,
                TaskRecordStatus::Interrupted,
                None,
                Some("not resumable: unreadable session cwd"),
            )
            .await;
            return;
        }
        None => bridge_workflow::executor::WorkflowRunContext {
            task_id: Some(task.clone()),
            observer: deps.observer.clone(),
            ..bridge_workflow::executor::WorkflowRunContext::default()
        },
    };
    let previous = match deps.task_store.get_attempt_locator(&task).await {
        Ok(Some(locator)) => locator,
        _ => {
            let _ = finalize_recovery(
                &deps.task_store,
                wt,
                TaskRecordStatus::Interrupted,
                None,
                Some("not resumable: missing durable attempt lineage"),
            )
            .await;
            return;
        }
    };
    let identity = match previous.identity.resume() {
        Ok(identity) => identity,
        Err(_) => {
            let _ = finalize_recovery(
                &deps.task_store,
                wt,
                TaskRecordStatus::Interrupted,
                None,
                Some("resume attempt identity overflow"),
            )
            .await;
            return;
        }
    };
    let next_locator = bridge_core::task_store::TaskAttemptLocator {
        identity: identity.clone(),
        telemetry_unavailable: None,
    };

    // The resumed attempt clock begins before its primary lineage CAS and all
    // optional ledger work.
    let attempt_started = std::time::Instant::now();
    // Consume the poison-pill slot and advance lineage in one store
    // transaction. Optional telemetry is reserved only after this primary CAS,
    // so a crash can skip an ordinal but can never reuse one.
    match deps
        .task_store
        .claim_recovery_attempt(wt, cap, deps.clock.now_ms(), &previous, &next_locator)
        .await
    {
        Ok(ResumeClaim::Exhausted) => {
            // Poison-pill guard: a task that keeps crashing the server is marked
            // Interrupted after `cap` attempts instead of looping forever.
            if let Err(e) = finalize_recovery(
                &deps.task_store,
                wt,
                TaskRecordStatus::Interrupted,
                None,
                Some("resume attempt cap exceeded"),
            )
            .await
            {
                tracing::warn!(task = task.as_str(), error = ?e, "resume scan: set_terminal(Interrupted/cap) failed");
            } else {
                tracing::info!(
                    task = task.as_str(),
                    "resume scan: interrupted (resume attempt cap exceeded)"
                );
            }
        }
        Ok(ResumeClaim::Resumable { attempt }) => {
            let mut summary_history = None;
            let (workload_fingerprint, workload_fingerprint_complete) = deps
                .executor
                .as_ref()
                .map(|executor| executor.workload_fingerprint(&graph))
                .unwrap_or_else(|| {
                    bridge_workflow::graph::workload_fingerprint_with(&graph, |_| None)
                });
            let reservation = bridge_core::workflow_history::AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: wt.workflow.clone(),
                task_class: "workflow".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                policy: "r2f0a".into(),
                workload_fingerprint,
                started_ms: deps.clock.now_ms(),
                workload_fingerprint_complete,
                prompt_acceptance: "not_dispatched".into(),
                pinned: false,
            };
            let structured_reservation = match authority
                .as_ref()
                .map(|authority| {
                    structured_history_reservation_v1(reservation.clone(), &authority.run_spec)
                })
                .transpose()
            {
                Ok(reservation) => reservation,
                Err(error) => {
                    tracing::warn!(task = task.as_str(), error = ?error, "resume scan: structured history reservation invalid");
                    let _ = finalize_detached(
                        &deps.task_store,
                        &deps.progress_hubs,
                        &task,
                        TaskRecordStatus::Interrupted,
                        None,
                        Some("not resumable: structured history reservation invalid"),
                        None,
                    )
                    .await;
                    return;
                }
            };
            let telemetry_unavailable = match &deps.workflow_history {
                Some(Ok(history)) => match match structured_reservation.as_ref() {
                    Some(structured) => history.reserve_v2(structured).await,
                    None => history.reserve(&reservation).await,
                } {
                    Ok(()) => {
                        summary_history = Some(history.clone());
                        None
                    }
                    Err(error) => Some(error.reason),
                },
                Some(Err(reason)) => Some(*reason),
                None => Some(bridge_core::workflow_history::LedgerUnavailableReason::Open),
            };
            let attempt_telemetry = AttemptTelemetryState::default();
            if let Some(reason) = telemetry_unavailable {
                attempt_telemetry.record(reason);
                deps.observer.record_workflow(
                    &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason },
                );
                if let Err(error) = deps
                    .task_store
                    .mark_attempt_telemetry_unavailable(&task, &identity.attempt_id, reason)
                    .await
                {
                    tracing::warn!(task = task.as_str(), error = ?error, "resume scan: telemetry marker persistence failed");
                }
            }
            let prompt_dispatch = summary_history.as_ref().map(|history| {
                workflow_prompt_dispatch_barrier_with_state(
                    history.clone(),
                    deps.task_store.clone(),
                    task.clone(),
                    identity.attempt_id.clone(),
                    deps.observer.clone(),
                    attempt_telemetry.clone(),
                )
            });
            let terminal_barrier = workflow_terminal_summary_barrier(
                summary_history,
                attempt_telemetry,
                deps.task_store.clone(),
                task.clone(),
                identity.clone(),
                deps.observer.clone(),
                wt.workflow.clone(),
                attempt_started,
                0,
            );
            if matches!(
                telemetry_unavailable,
                Some(
                    bridge_core::workflow_history::LedgerUnavailableReason::Collision
                        | bridge_core::workflow_history::LedgerUnavailableReason::UnsupportedConfiguration
                )
            ) {
                let reason = if telemetry_unavailable
                    == Some(bridge_core::workflow_history::LedgerUnavailableReason::Collision)
                {
                    "attempt identity collision"
                } else {
                    "unsupported history configuration"
                };
                let _ = finalize_detached_with_barrier(
                    &deps.task_store,
                    &deps.progress_hubs,
                    &task,
                    TaskRecordStatus::Interrupted,
                    None,
                    Some(reason),
                    None,
                    Some(&terminal_barrier),
                    "not_needed",
                )
                .await;
                return;
            }

            // Insert the progress hub BEFORE spawning (mirrors the fresh-submit
            // path) so a reattach subscriber can find it.
            let hub = Arc::new(TaskProgressHub::new());
            deps.progress_hubs
                .lock()
                .await
                .insert(task.clone(), hub.clone());
            // Register a fresh cancel token BEFORE spawning so a concurrent
            // tasks/cancel during resume can find and fire it.
            let token = tokio_util::sync::CancellationToken::new();
            deps.workflow_cancels
                .lock()
                .await
                .insert(task.clone(), token.clone());
            let run_id = identity.run_id().to_string();
            let graph = Arc::new(graph);
            let invocation = accounting.map(|service| {
                WorkflowAccountingInvocationV1::new(service, identity.clone(), graph.id.clone())
            });
            let _handle = spawn_detached_workflow_accounted(
                deps,
                task.clone(),
                wt.input.clone(),
                graph,
                run_id.clone(),
                token,
                seed,
                ctx,
                hub,
                prompt_dispatch,
                Some(terminal_barrier),
                authority,
                structured_seed,
                invocation,
            );
            tracing::info!(task = task.as_str(), attempt, run_id = %run_id, "resume scan: resumed from checkpoints");
        }
        Err(e) => {
            tracing::warn!(task = task.as_str(), error = ?e, "resume scan: atomic resume claim failed; skipping task");
        }
    }
}

pub async fn resume_non_batch_tasks(deps: &DetachedDeps, cap: u32) {
    resume_non_batch_tasks_with_accounting(deps, cap, None).await;
}

pub async fn resume_non_batch_tasks_with_accounting(
    deps: &DetachedDeps,
    cap: u32,
    accounting: Option<AccountingV1>,
) {
    let working = match deps.task_store.working_tasks().await {
        Ok(w) => w,
        Err(e) => {
            // A store that can't even be scanned at boot is logged and the scan is
            // skipped — `serve` still comes up (best-effort resume).
            tracing::warn!(error = ?e, "resume scan: working_tasks() failed; skipping boot resume");
            return;
        }
    };

    for wt in working {
        if wt.batch_id.is_some() {
            continue;
        }
        resume_one_working_task_with_accounting(deps, &wt, cap, accounting.clone()).await;
    }
}

pub async fn resume_working_tasks(deps: &DetachedDeps, cap: u32) {
    resume_non_batch_tasks(deps, cap).await;
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use crate::clock::ManualClock;
    use bridge_core::diagnostics::{
        DiagnosticEvent, DiagnosticPhase, DiagnosticRedactor, PersistedPhaseTransition,
        PersistedPhaseTransitionInput, PhaseStatus,
    };
    use bridge_core::domain::{AgentEntry, AgentKind, Part, RegistrySnapshot};
    use bridge_core::ids::{AgentId, NodeId, OperationId, SessionId, WorkflowId};
    use bridge_core::orch::UsageSnapshot;
    use bridge_core::ports::{
        AgentBackend, AgentRegistry, BackendObservers, BackendStream, DiagnosticObserver, Lease,
        ObsEvent, Observer, Resolved, Update,
    };
    use bridge_core::task_store::{MemoryTaskStore, TaskRecord, TaskRecordStatus, TaskStore};
    use bridge_core::workflow_history::WorkflowHistoryStore;
    use bridge_observ::{DropCounter, TurnLogObserver};
    use bridge_workflow::executor::WorkflowExecutor;
    use bridge_workflow::graph::{PanelConfig, RetryPolicy, WorkflowGraph, WorkflowNode};
    use std::collections::{BTreeMap, HashMap};
    use std::sync::{Arc, Mutex as StdMutex};

    struct NoopLease;
    impl Lease for NoopLease {}

    #[derive(Clone)]
    struct NoopObserver;
    impl Observer for NoopObserver {
        fn record(&self, _: &ObsEvent<'_>) {}
    }

    fn turn_log_observer(store: Arc<dyn TaskStore>) -> Arc<TurnLogObserver> {
        Arc::new(TurnLogObserver::new(
            store,
            DropCounter::disabled(),
            64,
            Arc::new(|| 1_000),
        ))
    }

    fn make_task_record(id: &str) -> TaskRecord {
        TaskRecord {
            id: TaskId::parse(id).unwrap(),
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
            session_cwd: None,
            batch_id: None,
            item_id: None,
            artifacts_purged_at: None,
        }
    }

    async fn create_resumable_task(store: &Arc<dyn TaskStore>, mut record: TaskRecord) -> TaskId {
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str().to_owned()).unwrap();
        record.id = task.clone();
        store.create(&record).await.unwrap();
        store
            .put_attempt_locator(
                &task,
                &bridge_core::task_store::TaskAttemptLocator {
                    identity,
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        task
    }

    fn diagnostic_event(phase: DiagnosticPhase, status: PhaseStatus) -> DiagnosticEvent {
        DiagnosticEvent::new(
            PersistedPhaseTransition::build(
                PersistedPhaseTransitionInput {
                    phase,
                    status,
                    at_ms: 10,
                    operation: None,
                    code: None,
                    auth: None,
                },
                &DiagnosticRedactor::default(),
            )
            .unwrap(),
            None,
        )
        .unwrap()
    }

    async fn wait_turn_rows_for_task(
        store: &Arc<dyn TaskStore>,
        task: &TaskId,
    ) -> Vec<bridge_core::task_store::TurnLogRow> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let rows = store.turn_log_rows_for_task(task, 16).await.unwrap();
            if !rows.is_empty() {
                return rows;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for turn_log rows for {}",
                task.as_str()
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[derive(Default)]
    struct PromptRec {
        prompts: StdMutex<Vec<String>>,
        /// The heartbeat key of every turn staged on the backend.
        observer_keys: StdMutex<Vec<Option<String>>>,
    }

    struct RecordingBackend {
        rec: Arc<PromptRec>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for RecordingBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.rec
                .prompts
                .lock()
                .unwrap()
                .push(parts.iter().map(|p| p.text.clone()).collect());
            Ok(Box::pin(tokio_stream::iter(vec![
                Ok(Update::Text("FINAL".into())),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ])))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn configure_turn(
            &self,
            _session: &SessionId,
            meta: bridge_core::permission::TurnMeta,
        ) {
            self.rec
                .observer_keys
                .lock()
                .unwrap()
                .push(meta.liveness.observer_key);
        }
    }

    struct RecordingRegistry {
        synth: Arc<PromptRec>,
    }

    impl RecordingRegistry {
        fn entry(id: &AgentId) -> AgentEntry {
            AgentEntry {
                id: id.clone(),
                cmd: Some("x".into()),
                base_url: None,
                api_key_env: None,
                args: vec![],
                kind: AgentKind::Acp,
                model_provider: None,
                model: None,
                effort: None,
                mode: None,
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
                extensions: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentRegistry for RecordingRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            if id.as_str() != "synth" {
                return Err(BridgeError::UnknownAgent {
                    id: id.as_str().into(),
                });
            }
            Ok(Resolved {
                entry: Arc::new(Self::entry(id)),
                backend: Arc::new(RecordingBackend {
                    rec: self.synth.clone(),
                }),
                lease: Box::new(NoopLease),
            })
        }

        async fn resolve_observed(
            &self,
            id: &AgentId,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<Resolved, BridgeError> {
            observer
                .record(diagnostic_event(
                    DiagnosticPhase::Resolve,
                    PhaseStatus::Started,
                ))
                .await?;
            let resolved = self.resolve(id).await?;
            observer
                .record(diagnostic_event(
                    DiagnosticPhase::Resolve,
                    PhaseStatus::Completed,
                ))
                .await?;
            Ok(resolved)
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("synth").unwrap()
        }

        async fn apply(&self, _snapshot: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        fn entry_snapshot(&self, id: &AgentId) -> Option<Arc<AgentEntry>> {
            (id.as_str() == "synth").then(|| Arc::new(Self::entry(id)))
        }

        fn list(&self) -> Vec<AgentId> {
            vec![AgentId::parse("synth").unwrap()]
        }
    }

    #[derive(Default)]
    struct DetachedEvidenceState {
        saw_binding: std::sync::atomic::AtomicBool,
    }

    struct DetachedEvidenceBackend {
        state: Arc<DetachedEvidenceState>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for DetachedEvidenceBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            panic!("detached workflow must use prompt_with_observers")
        }

        async fn prompt_with_observers(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
            observers: BackendObservers,
        ) -> Result<BackendStream, BridgeError> {
            observers
                .rich
                .as_ref()
                .expect("detached workflow owns a durable rich sink")
                .record(bridge_core::orch::OrchEventKind::Plan { entries: vec![] });
            if let Some(binding) = observers.terminal_evidence.binding() {
                self.state
                    .saw_binding
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let acceptance = observers.terminal_evidence.accept(
                    bridge_core::terminal_evidence::TurnEvidenceEnvelope {
                        version: bridge_core::terminal_evidence::TURN_EVIDENCE_VERSION.into(),
                        generation: binding.generation,
                        session_id: binding.session_id,
                        turn_id: binding.turn_id,
                        attempt_id: binding.attempt_id,
                        marker_nonce: binding.marker_nonce,
                        native_turn_id: "native-detached".into(),
                        sequence: 1,
                        producer: bridge_core::terminal_evidence::ProducerTerminal::Completed,
                        final_presence: bridge_core::terminal_evidence::FinalPresence::Nonempty,
                        ordered_notifications_drained: true,
                        complete: true,
                    },
                );
                assert_eq!(
                    acceptance,
                    bridge_core::terminal_evidence::EvidenceAcceptance::Accepted
                );
            }
            let _ = observers.activity.record(
                bridge_core::attempt_activity::AttemptPhase::Provider,
                bridge_core::attempt_activity::ActivityReason::MessageDelta,
                5,
            );
            Ok(Box::pin(tokio_stream::iter(vec![
                Ok(Update::FinalAnswer("FINAL".into())),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ])))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        fn terminal_evidence_capability(
            &self,
        ) -> bridge_core::terminal_evidence::EvidenceCapability {
            bridge_core::terminal_evidence::EvidenceCapability::V1
        }

        fn bridge_owned_acp_child_liveness(
            &self,
        ) -> bridge_core::terminal_evidence::AcpChildLiveness {
            bridge_core::terminal_evidence::AcpChildLiveness::Exited
        }
    }

    struct DetachedEvidenceRegistry {
        state: Arc<DetachedEvidenceState>,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for DetachedEvidenceRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            Ok(Resolved {
                entry: Arc::new(AgentEntry {
                    id: id.clone(),
                    cmd: Some("scripted".into()),
                    base_url: None,
                    api_key_env: None,
                    args: vec![],
                    kind: AgentKind::Acp,
                    model_provider: None,
                    model: None,
                    effort: None,
                    mode: None,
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
                    extensions: Default::default(),
                }),
                backend: Arc::new(DetachedEvidenceBackend {
                    state: self.state.clone(),
                }),
                lease: Box::new(NoopLease),
            })
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("synth").unwrap()
        }

        async fn apply(&self, _snapshot: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        fn list(&self) -> Vec<AgentId> {
            vec![AgentId::parse("synth").unwrap()]
        }
    }
    pub(super) struct SelectiveFailureStore {
        pub(super) inner: MemoryTaskStore,
        pub(super) fail_checkpoint: bool,
        pub(super) fail_diagnostic: bool,
        pub(super) fail_primary_terminal: bool,
        pub(super) fail_marker: bool,
        pub(super) fail_projection_ready: bool,
    }

    #[async_trait::async_trait]
    impl bridge_core::harvest::HarvestAuditStore for SelectiveFailureStore {
        async fn commit_bundle(
            &self,
            raw: bridge_core::harvest::HarvestRawRecordV1,
            decision: bridge_core::harvest::HarvestSanitizationDecisionV1,
        ) -> Result<
            bridge_core::harvest::HarvestAuditCommit,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            self.inner.commit_bundle(raw, decision).await
        }

        async fn get_by_audit_id(
            &self,
            audit_id: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            self.inner.get_by_audit_id(audit_id).await
        }

        async fn get_by_attempt_key(
            &self,
            run_id: &str,
            node_id: &str,
            attempt_id: u32,
            turn_id: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            self.inner
                .get_by_attempt_key(run_id, node_id, attempt_id, turn_id)
                .await
        }

        async fn list_by_task_id(
            &self,
            task_id: &str,
            after_audit_id: Option<&str>,
            limit: u32,
        ) -> Result<
            Vec<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            self.inner
                .list_by_task_id(task_id, after_audit_id, limit)
                .await
        }
    }

    #[async_trait::async_trait]
    impl TaskStore for SelectiveFailureStore {
        async fn create(&self, rec: &TaskRecord) -> Result<(), BridgeError> {
            self.inner.create(rec).await
        }

        async fn create_with_attempt_locator(
            &self,
            rec: &TaskRecord,
            locator: &bridge_core::task_store::TaskAttemptLocator,
        ) -> Result<(), BridgeError> {
            self.inner.create_with_attempt_locator(rec, locator).await
        }

        async fn set_terminal(
            &self,
            id: &TaskId,
            status: TaskRecordStatus,
            result: Option<&str>,
            error: Option<&str>,
            updated_ms: i64,
        ) -> Result<(), BridgeError> {
            self.inner
                .set_terminal(id, status, result, error, updated_ms)
                .await
        }

        async fn get(&self, id: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
            self.inner.get(id).await
        }

        async fn mark_attempt_telemetry_unavailable(
            &self,
            task: &TaskId,
            attempt: &bridge_core::ids::AttemptId,
            reason: bridge_core::workflow_history::LedgerUnavailableReason,
        ) -> Result<(), BridgeError> {
            if self.fail_marker {
                return Err(BridgeError::StoreFailure);
            }
            self.inner
                .mark_attempt_telemetry_unavailable(task, attempt, reason)
                .await
        }

        async fn get_attempt_locator(
            &self,
            task: &TaskId,
        ) -> Result<Option<bridge_core::task_store::TaskAttemptLocator>, BridgeError> {
            self.inner.get_attempt_locator(task).await
        }

        async fn list(&self, limit: usize) -> Result<Vec<TaskRecord>, BridgeError> {
            self.inner.list(limit).await
        }

        async fn sweep_interrupted(&self, updated_ms: i64) -> Result<u64, BridgeError> {
            self.inner.sweep_interrupted(updated_ms).await
        }

        async fn cancel_if_working(
            &self,
            id: &TaskId,
            updated_ms: i64,
        ) -> Result<bool, BridgeError> {
            self.inner.cancel_if_working(id, updated_ms).await
        }

        async fn put_node_checkpoint(
            &self,
            task: &TaskId,
            node: &NodeId,
            output: &str,
            ok: bool,
            ts: i64,
        ) -> Result<(), BridgeError> {
            self.inner
                .put_node_checkpoint(task, node, output, ok, ts)
                .await
        }

        async fn node_checkpoints(
            &self,
            task: &TaskId,
        ) -> Result<Vec<(NodeId, String, bool, Option<UsageSnapshot>)>, BridgeError> {
            self.inner.node_checkpoints(task).await
        }

        async fn claim_resume_attempt(
            &self,
            task: &TaskId,
            cap: u32,
            now_ms: i64,
        ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
            self.inner.claim_resume_attempt(task, cap, now_ms).await
        }

        async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
            self.inner.working_tasks().await
        }

        async fn record_node_started(
            &self,
            task: &TaskId,
            node: &NodeId,
            operation_id: &OperationId,
            ts: i64,
        ) -> Result<i64, BridgeError> {
            self.inner
                .record_node_started(task, node, operation_id, ts)
                .await
        }

        async fn put_node_checkpoint_sequenced(
            &self,
            task: &TaskId,
            node: &NodeId,
            operation_id: &OperationId,
            output: &str,
            ok: bool,
            ts: i64,
            usage: Option<&UsageSnapshot>,
        ) -> Result<i64, BridgeError> {
            if self.fail_checkpoint {
                return Err(BridgeError::StoreFailure);
            }
            self.inner
                .put_node_checkpoint_sequenced(task, node, operation_id, output, ok, ts, usage)
                .await
        }

        async fn set_terminal_sequenced(
            &self,
            task: &TaskId,
            operation_id: &OperationId,
            status: TaskRecordStatus,
            result: Option<&str>,
            error: Option<&str>,
            ts: i64,
        ) -> Result<i64, BridgeError> {
            self.inner
                .set_terminal_sequenced(task, operation_id, status, result, error, ts)
                .await
        }

        async fn set_terminal_sequenced_pending(
            &self,
            task: &TaskId,
            operation_id: &OperationId,
            status: TaskRecordStatus,
            result: Option<&str>,
            error: Option<&str>,
            ts: i64,
            attempt_id: &bridge_core::ids::AttemptId,
            terminal: &bridge_core::workflow_history::AttemptTerminal,
        ) -> Result<i64, BridgeError> {
            if self.fail_primary_terminal {
                return Err(BridgeError::StoreFailure);
            }
            self.inner
                .set_terminal_sequenced_pending(
                    task,
                    operation_id,
                    status,
                    result,
                    error,
                    ts,
                    attempt_id,
                    terminal,
                )
                .await
        }

        async fn pending_terminal_projection(
            &self,
            task: &TaskId,
        ) -> Result<Option<bridge_core::task_store::PendingTerminalProjection>, BridgeError>
        {
            self.inner.pending_terminal_projection(task).await
        }

        async fn mark_terminal_projection_ready(
            &self,
            task: &TaskId,
            attempt_id: &bridge_core::ids::AttemptId,
        ) -> Result<(), BridgeError> {
            if self.fail_projection_ready {
                return Err(BridgeError::StoreFailure);
            }
            self.inner
                .mark_terminal_projection_ready(task, attempt_id)
                .await
        }

        async fn record_event_sequenced(
            &self,
            task: &TaskId,
            operation_id: &OperationId,
            ts: i64,
            kind: bridge_core::orch::OrchEventKind,
        ) -> Result<i64, BridgeError> {
            if self.fail_diagnostic
                && matches!(
                    &kind,
                    bridge_core::orch::OrchEventKind::Progress { progress }
                        if progress.diagnostic_event().is_some()
                )
            {
                return Err(BridgeError::StoreFailure);
            }
            self.inner
                .record_event_sequenced(task, operation_id, ts, kind)
                .await
        }

        async fn journal_from(
            &self,
            task: &TaskId,
            after_seq: i64,
        ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
            self.inner.journal_from(task, after_seq).await
        }

        async fn progress_snapshot(
            &self,
            task: &TaskId,
        ) -> Result<bridge_core::task_store::TaskProgressSnapshot, BridgeError> {
            self.inner.progress_snapshot(task).await
        }
    }

    fn panel_graph() -> Arc<WorkflowGraph> {
        let node = |id: &str, agent: &str, inputs: &[&str], prompt: &str| WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: NodeId::parse(id).unwrap(),
            agent: AgentId::parse(agent).unwrap(),
            prompt_template: prompt.into(),
            inputs: inputs
                .iter()
                .map(|input| NodeId::parse(*input).unwrap())
                .collect(),
            retry: None,
            harvest_sanitization: None,
        };
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("panel").unwrap(),
            nodes: vec![
                node("codex", "codex", &[], "review {{input}}"),
                node("claude", "claude", &[], "review {{input}}"),
                node(
                    "synth",
                    "synth",
                    &["codex", "claude"],
                    "merge {{codex}} + {{claude}}\n{{workflow.costs}}",
                ),
            ],
            panel: Some(PanelConfig {
                weights: BTreeMap::from([("usage".into(), 0.2), ("benefit".into(), 0.8)]),
            }),
            controls: None,
        })
    }

    fn single_retry_graph() -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("retry-resume").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: NodeId::parse("only").unwrap(),
                agent: AgentId::parse("synth").unwrap(),
                prompt_template: "resume {{input}}".into(),
                inputs: vec![],
                retry: Some(RetryPolicy {
                    max_attempts: 5,
                    backoff_ms: 60_000,
                    backoff_cap_ms: None,
                }),
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        })
    }

    #[tokio::test]
    async fn detached_v3_reservation_uses_exact_fresh_authority_and_snapshot() {
        use bridge_core::execution_policy::{
            ExecutionPolicyInvocationV1, HistoryAllocationKindV1, LedgerAdmissionV1,
        };
        use bridge_workflow::admission::{
            DirectWorkflowCheckoutPlannerV1, WorkflowAdmissionRequestV1, WorkflowAdmissionV1,
        };

        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let graph = single_retry_graph();
        let admission = WorkflowAdmissionV1::new(
            Arc::new(RecordingRegistry {
                synth: Arc::new(PromptRec::default()),
            }),
            Arc::new(DirectWorkflowCheckoutPlannerV1),
            bridge_core::SessionCwd::parse("/tmp").unwrap(),
            None,
        );
        let fresh = admission
            .freeze_fresh_v3(
                identity.clone(),
                WorkflowAdmissionRequestV1 {
                    attempt_id: identity.attempt_id.clone(),
                    graph: graph.clone(),
                    requested_session_cwd: Some(bridge_core::SessionCwd::parse("/tmp").unwrap()),
                    policy_invocation: ExecutionPolicyInvocationV1::default(),
                    ledger_admission: LedgerAdmissionV1::HistoryLedgerAdmitted {
                        kind: HistoryAllocationKindV1::Configured,
                    },
                    r2f1b: None,
                },
            )
            .await
            .unwrap();
        let reservation = detached_v3_attempt_reservation(&fresh.admitted, &fresh.snapshot, 123)
            .expect("fresh authority and snapshot must derive one V3 reservation");
        assert_eq!(reservation.reservation.identity, identity);
        assert_eq!(
            reservation.reservation.task_id.as_ref().unwrap().as_str(),
            identity.execution_id.as_str()
        );
        assert_eq!(reservation.reservation.workflow, graph.id.as_str());
        assert_eq!(reservation.reservation.started_ms, 123);
        assert_eq!(
            reservation.controls_fingerprint,
            fresh.snapshot.delivery_spec.controls_fingerprint
        );
        assert_eq!(reservation.expected_node_count, 1);
        assert_eq!(reservation.nodes[0].node.as_str(), "only");
        assert!(reservation.validate().is_ok());

        let mut successor = fresh.snapshot.clone();
        successor.attempt = identity.resume().unwrap();
        assert!(detached_v3_attempt_reservation(&fresh.admitted, &successor, 123).is_err());
        assert!(detached_v3_attempt_reservation(&fresh.admitted, &fresh.snapshot, 0).is_err());

        let mut rewrapped = fresh.admitted.clone();
        let public = rewrapped.r2f1b.as_ref().unwrap().as_ref().clone();
        rewrapped.r2f1b = Some(Arc::new(public));
        assert!(
            detached_v3_attempt_reservation(&rewrapped, &fresh.snapshot, 123).is_err(),
            "equal-valued rewrapped public R2f1b authority must not satisfy fresh custody"
        );
    }

    fn two_provider_turn_graph() -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("two-turns").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("first").unwrap(),
                    agent: AgentId::parse("synth").unwrap(),
                    prompt_template: "first {{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("second").unwrap(),
                    agent: AgentId::parse("synth").unwrap(),
                    prompt_template: "second {{first}}".into(),
                    inputs: vec![NodeId::parse("first").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        })
    }
    fn detached_deps_with_observer(
        store: Arc<dyn TaskStore>,
        observer: Arc<dyn Observer>,
        graph: Arc<WorkflowGraph>,
    ) -> DetachedDeps {
        let synth = Arc::new(PromptRec::default());
        DetachedDeps {
            task_store: store,
            executor: Some(Arc::new(WorkflowExecutor::new(Arc::new(
                RecordingRegistry { synth },
            )))),
            workflows: Arc::new(HashMap::from([(graph.id.clone(), graph)])),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer,
            workflow_history: None,
            workflow_admission: None,
        }
    }

    #[derive(Clone, Copy)]
    enum RichRaceRole {
        CheckpointOwner,
        PendingRichSibling,
        Synth,
    }

    struct RichRaceBackend {
        role: RichRaceRole,
        sibling_recorded: Arc<tokio::sync::Notify>,
        cancels: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for RichRaceBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            panic!("detached rich ownership must use prompt_with_observers")
        }

        async fn prompt_with_observers(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
            observers: BackendObservers,
        ) -> Result<BackendStream, BridgeError> {
            match self.role {
                RichRaceRole::CheckpointOwner => {
                    self.sibling_recorded.notified().await;
                    // A non-empty final message: since the empty-final-turn policy,
                    // a bare `Done` with no text is a node *failure* (fresh-session
                    // retry), which would never reach the checkpoint write this
                    // test exists to fail.
                    Ok(Box::pin(tokio_stream::iter(vec![
                        Ok(Update::Text("checkpoint complete".into())),
                        Ok(Update::Done {
                            stop_reason: "end_turn".into(),
                            prefix_attestation: Default::default(),
                        }),
                    ])))
                }
                RichRaceRole::PendingRichSibling => {
                    observers
                        .rich
                        .expect("detached owner supplies a rich sink")
                        .record(bridge_core::orch::OrchEventKind::Plan { entries: vec![] });
                    self.sibling_recorded.notify_one();
                    Ok(Box::pin(futures::stream::pending()))
                }
                RichRaceRole::Synth => panic!("cancellation must prevent synth scheduling"),
            }
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            self.cancels
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    struct RichRaceRegistry {
        sibling_recorded: Arc<tokio::sync::Notify>,
        sibling_cancels: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl RichRaceRegistry {
        fn entry(id: &AgentId) -> AgentEntry {
            AgentEntry {
                id: id.clone(),
                cmd: Some("x".into()),
                base_url: None,
                api_key_env: None,
                args: vec![],
                kind: AgentKind::Acp,
                model_provider: None,
                model: None,
                effort: None,
                mode: None,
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
                extensions: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentRegistry for RichRaceRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            let (role, cancels) = match id.as_str() {
                "checkpoint" => (
                    RichRaceRole::CheckpointOwner,
                    Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                ),
                "pending" => (
                    RichRaceRole::PendingRichSibling,
                    self.sibling_cancels.clone(),
                ),
                "synth" => (
                    RichRaceRole::Synth,
                    Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                ),
                other => return Err(BridgeError::UnknownAgent { id: other.into() }),
            };
            Ok(Resolved {
                entry: Arc::new(Self::entry(id)),
                backend: Arc::new(RichRaceBackend {
                    role,
                    sibling_recorded: self.sibling_recorded.clone(),
                    cancels,
                }),
                lease: Box::new(NoopLease),
            })
        }

        async fn resolve_observed(
            &self,
            id: &AgentId,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<Resolved, BridgeError> {
            observer
                .record(diagnostic_event(
                    DiagnosticPhase::Resolve,
                    PhaseStatus::Started,
                ))
                .await?;
            let resolved = self.resolve(id).await?;
            observer
                .record(diagnostic_event(
                    DiagnosticPhase::Resolve,
                    PhaseStatus::Completed,
                ))
                .await?;
            Ok(resolved)
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("checkpoint").unwrap()
        }

        async fn apply(&self, _snapshot: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        fn list(&self) -> Vec<AgentId> {
            ["checkpoint", "pending", "synth"]
                .into_iter()
                .map(|id| AgentId::parse(id).unwrap())
                .collect()
        }
    }

    fn rich_race_graph() -> Arc<WorkflowGraph> {
        let node = |id: &str, agent: &str, inputs: &[&str]| WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: NodeId::parse(id).unwrap(),
            agent: AgentId::parse(agent).unwrap(),
            prompt_template: "{{input}}".into(),
            inputs: inputs
                .iter()
                .map(|input| NodeId::parse(*input).unwrap())
                .collect(),
            retry: None,
            harvest_sanitization: None,
        };
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("rich-race").unwrap(),
            nodes: vec![
                node("checkpoint", "checkpoint", &[]),
                node("pending", "pending", &[]),
                node("synth", "synth", &["checkpoint", "pending"]),
            ],
            panel: None,
            controls: None,
        })
    }

    #[tokio::test]
    async fn detached_checkpoint_failure_flushes_inflight_sibling_before_terminal_failure() {
        let store = Arc::new(SelectiveFailureStore {
            inner: MemoryTaskStore::new(),
            fail_checkpoint: true,
            fail_diagnostic: false,
            fail_primary_terminal: false,
            fail_marker: false,
            fail_projection_ready: false,
        });
        let task = TaskId::parse("t-detached-checkpoint-rich-race").unwrap();
        store
            .create(&make_task_record(task.as_str()))
            .await
            .unwrap();
        let graph = rich_race_graph();
        let sibling_recorded = Arc::new(tokio::sync::Notify::new());
        let sibling_cancels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: Some(Arc::new(WorkflowExecutor::new(Arc::new(
                RichRaceRegistry {
                    sibling_recorded,
                    sibling_cancels: sibling_cancels.clone(),
                },
            )))),
            workflows: Arc::new(HashMap::from([(graph.id.clone(), graph.clone())])),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: None,
            workflow_admission: None,
        };
        let hub = Arc::new(TaskProgressHub::new());
        deps.progress_hubs
            .lock()
            .await
            .insert(task.clone(), hub.clone());

        let handle = spawn_detached_workflow(
            &deps,
            task.clone(),
            "input".into(),
            graph,
            task.as_str().into(),
            CancellationToken::new(),
            HashMap::new(),
            WorkflowRunContext::default(),
            hub,
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("detached failure must cancel and drain the pending sibling")
            .unwrap();

        assert_eq!(sibling_cancels.load(std::sync::atomic::Ordering::SeqCst), 1);
        let journal = store.journal_from(&task, -1).await.unwrap();
        assert_eq!(
            journal
                .iter()
                .filter(|event| {
                    matches!(&event.kind, bridge_core::orch::OrchEventKind::Plan { .. })
                })
                .count(),
            1,
            "the pending sibling's accepted rich event must flush before failure returns"
        );
        assert_eq!(
            store.get(&task).await.unwrap().unwrap().status,
            TaskRecordStatus::Failed
        );
    }

    #[tokio::test]
    async fn r2f0b_real_detached_spawn_composes_progress_and_attempt_telemetry() {
        let state = Arc::new(DetachedEvidenceState::default());
        let concrete_store = Arc::new(MemoryTaskStore::new());
        let store: Arc<dyn TaskStore> = concrete_store.clone();
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        concrete_store
            .create_with_attempt_locator(
                &make_task_record(task.as_str()),
                &bridge_core::task_store::TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
        history
            .reserve(&bridge_core::workflow_history::AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: "retry-resume".into(),
                task_class: "workflow".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                policy: "r2f0b".into(),
                workload_fingerprint: "detached-composition".into(),
                started_ms: 1,
                workload_fingerprint_complete: true,
                prompt_acceptance: "dispatch_uncertain".into(),
                pinned: false,
            })
            .await
            .unwrap();
        let graph = single_retry_graph();
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: Some(Arc::new(WorkflowExecutor::new(Arc::new(
                DetachedEvidenceRegistry {
                    state: state.clone(),
                },
            )))),
            workflows: Arc::new(HashMap::from([(graph.id.clone(), graph.clone())])),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: Some(Ok(history.clone())),
            workflow_admission: None,
        };
        let hub = Arc::new(TaskProgressHub::new());
        deps.progress_hubs
            .lock()
            .await
            .insert(task.clone(), hub.clone());
        let barrier = workflow_terminal_summary_barrier(
            Some(history.clone()),
            AttemptTelemetryState::default(),
            store.clone(),
            task.clone(),
            identity.clone(),
            Arc::new(NoopObserver),
            "retry-resume".into(),
            std::time::Instant::now(),
            0,
        );

        let completed = spawn_detached_workflow_with_attempt_barriers(
            &deps,
            task.clone(),
            "private detached prompt".into(),
            graph,
            identity.run_id().into(),
            CancellationToken::new(),
            HashMap::new(),
            WorkflowRunContext::default(),
            hub,
            None,
            Some(barrier),
        )
        .await
        .unwrap();
        assert!(completed);
        assert!(state.saw_binding.load(std::sync::atomic::Ordering::SeqCst));

        let terminal = history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .unwrap();
        assert_eq!(terminal.outcome, "completed");
        assert_eq!(terminal.terminal_reason, "completed_final");
        assert_eq!(terminal.terminal_evidence_capability, "v1");
        assert!(terminal.terminal_evidence_complete);
        let tally = history
            .activity_tally(&identity.attempt_id)
            .await
            .unwrap()
            .expect("detached activity enrichment persisted");
        assert!(tally.meaningful_progress > 0);
        let journal = store.journal_from(&task, -1).await.unwrap();
        assert!(journal
            .iter()
            .any(|event| matches!(event.kind, bridge_core::orch::OrchEventKind::Plan { .. })));

        let encoded = serde_json::to_string(&(terminal, tally)).unwrap();
        for private in [
            "private detached prompt",
            "native-detached",
            identity.attempt_id.as_str(),
        ] {
            assert!(!encoded.contains(private), "activity leaked {private:?}");
        }
    }

    #[tokio::test]
    async fn r2f0b_real_detached_two_turn_projection_is_bounded_and_valid() {
        let state = Arc::new(DetachedEvidenceState::default());
        let concrete_store = Arc::new(MemoryTaskStore::new());
        let store: Arc<dyn TaskStore> = concrete_store.clone();
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        concrete_store
            .create_with_attempt_locator(
                &make_task_record(task.as_str()),
                &bridge_core::task_store::TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
        history
            .reserve(&bridge_core::workflow_history::AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: "two-turns".into(),
                task_class: "workflow".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                policy: "r2f0b".into(),
                workload_fingerprint: "two-turn-projection".into(),
                started_ms: 1,
                workload_fingerprint_complete: true,
                prompt_acceptance: "dispatch_uncertain".into(),
                pinned: false,
            })
            .await
            .unwrap();
        let graph = two_provider_turn_graph();
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: Some(Arc::new(WorkflowExecutor::new(Arc::new(
                DetachedEvidenceRegistry { state },
            )))),
            workflows: Arc::new(HashMap::from([(graph.id.clone(), graph.clone())])),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: Some(Ok(history.clone())),
            workflow_admission: None,
        };
        let hub = Arc::new(TaskProgressHub::new());
        deps.progress_hubs
            .lock()
            .await
            .insert(task.clone(), hub.clone());
        let barrier = workflow_terminal_summary_barrier(
            Some(history.clone()),
            AttemptTelemetryState::default(),
            store,
            task.clone(),
            identity.clone(),
            Arc::new(NoopObserver),
            "two-turns".into(),
            std::time::Instant::now(),
            0,
        );

        let completed = spawn_detached_workflow_with_attempt_barriers(
            &deps,
            task,
            "input".into(),
            graph,
            identity.run_id().into(),
            CancellationToken::new(),
            HashMap::new(),
            WorkflowRunContext::default(),
            hub,
            None,
            Some(barrier),
        )
        .await
        .unwrap();
        assert!(completed);

        let terminal = history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .expect("multi-turn attempt terminalized");
        terminal.validate().unwrap();
        assert_eq!(terminal.outcome, "completed");
        assert_eq!(terminal.producer_terminal, "unknown");
        assert_eq!(terminal.final_message, "unknown");
        assert_eq!(terminal.terminal_evidence_capability, "unknown");
        assert!(!terminal.terminal_evidence_complete);
        let value = serde_json::to_value(&terminal).unwrap();
        assert_eq!(value["terminal_evidence_counts"]["reached"], 2);
        assert_eq!(value["terminal_evidence_counts"]["valid"], 2);
        assert_eq!(value["terminal_evidence_counts"]["missing"], 0);
        assert_eq!(value["terminal_evidence_counts"]["invalid"], 0);
    }
    #[tokio::test]
    async fn spawn_detached_workflow_overwrites_ctx_task_id() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let turnlog = turn_log_observer(store.clone());
        let graph = single_retry_graph();
        let deps = detached_deps_with_observer(store.clone(), turnlog.clone(), graph.clone());

        let cases = vec![
            ("t-overwrite-missing", None),
            (
                "t-overwrite-conflict",
                Some(TaskId::parse("t-wrong-owner").unwrap()),
            ),
        ];
        for (task_raw, supplied_task_id) in cases {
            let task = TaskId::parse(task_raw).unwrap();
            store.create(&make_task_record(task_raw)).await.unwrap();
            let hub = Arc::new(TaskProgressHub::new());
            deps.progress_hubs
                .lock()
                .await
                .insert(task.clone(), hub.clone());
            let handle = spawn_detached_workflow(
                &deps,
                task.clone(),
                "DIFF".into(),
                graph.clone(),
                task.as_str().to_string(),
                CancellationToken::new(),
                HashMap::new(),
                WorkflowRunContext {
                    task_id: supplied_task_id,
                    observer: turnlog.clone(),
                    ..WorkflowRunContext::default()
                },
                hub,
            );
            handle.await.unwrap();
            turnlog.flush().await;

            let rows = wait_turn_rows_for_task(&store, &task).await;
            assert!(
                rows.iter()
                    .all(|row| row.task_id.as_ref().map(|id| id.as_str()) == Some(task.as_str())),
                "detached runner must persist authoritative task_id for {task_raw}: {rows:?}"
            );
        }
    }

    /// I3: the detached runner owns the heartbeat key as it owns the task id: every turn of a
    /// served, batch or resumed workflow is found by `TaskLiveness` under the task id, whatever
    /// key the caller supplied.
    #[tokio::test]
    async fn spawn_detached_workflow_keys_its_turns_by_the_task_id() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let turnlog = turn_log_observer(store.clone());
        let graph = single_retry_graph();
        let synth = Arc::new(PromptRec::default());
        let deps = DetachedDeps {
            executor: Some(Arc::new(WorkflowExecutor::new(Arc::new(
                RecordingRegistry {
                    synth: synth.clone(),
                },
            )))),
            ..detached_deps_with_observer(store.clone(), turnlog.clone(), graph.clone())
        };
        let task = TaskId::parse("t-observed-owner").unwrap();
        store
            .create(&make_task_record(task.as_str()))
            .await
            .unwrap();
        let hub = Arc::new(TaskProgressHub::new());
        deps.progress_hubs
            .lock()
            .await
            .insert(task.clone(), hub.clone());

        let handle = spawn_detached_workflow(
            &deps,
            task.clone(),
            "DIFF".into(),
            graph.clone(),
            "attempt-observed".into(),
            CancellationToken::new(),
            HashMap::new(),
            WorkflowRunContext {
                observer_key: Some("stale-key".into()),
                observer: turnlog.clone(),
                ..WorkflowRunContext::default()
            },
            hub,
        );
        assert!(handle.await.unwrap());

        let keys = synth.observer_keys.lock().unwrap().clone();
        assert!(!keys.is_empty(), "the workflow staged its turns");
        assert!(
            keys.iter()
                .all(|key| key.as_deref() == Some("t-observed-owner")),
            "{keys:?}"
        );
    }

    #[tokio::test]
    async fn detached_fresh_turn_persists_task_id() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let turnlog = turn_log_observer(store.clone());
        let graph = single_retry_graph();
        let deps = detached_deps_with_observer(store.clone(), turnlog.clone(), graph.clone());
        let task = TaskId::parse("t-detached-fresh-owner").unwrap();
        store
            .create(&make_task_record(task.as_str()))
            .await
            .unwrap();

        let handle = spawn_detached_workflow_for_test(
            &deps,
            task.clone(),
            vec!["DIFF".into()],
            graph.id.clone(),
        )
        .await;
        handle.await.unwrap();
        turnlog.flush().await;

        let rows = wait_turn_rows_for_task(&store, &task).await;
        assert!(rows.iter().all(|row| row.task_id == Some(task.clone())));

        let journal = store.journal_from(&task, -1).await.unwrap();
        let diagnostics: Vec<_> = journal
            .iter()
            .filter_map(|event| match &event.kind {
                bridge_core::orch::OrchEventKind::Progress { progress } => {
                    progress.diagnostic_event()
                }
                _ => None,
            })
            .collect();
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].transition().status(), PhaseStatus::Started);
        assert_eq!(diagnostics[1].transition().status(), PhaseStatus::Completed);
    }

    #[tokio::test]
    async fn detached_diagnostic_write_failure_is_fatal_before_backend_prompt() {
        let store: Arc<dyn TaskStore> = Arc::new(SelectiveFailureStore {
            inner: MemoryTaskStore::new(),
            fail_checkpoint: false,
            fail_diagnostic: true,
            fail_primary_terminal: false,
            fail_marker: false,
            fail_projection_ready: false,
        });
        let task = TaskId::parse("t-detached-diagnostic-write-fails").unwrap();
        store
            .create(&make_task_record(task.as_str()))
            .await
            .unwrap();
        let graph = single_retry_graph();
        let prompts = Arc::new(PromptRec::default());
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: Some(Arc::new(WorkflowExecutor::new(Arc::new(
                RecordingRegistry {
                    synth: prompts.clone(),
                },
            )))),
            workflows: Arc::new(HashMap::from([(graph.id.clone(), graph.clone())])),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: None,
            workflow_admission: None,
        };

        let handle = spawn_detached_workflow_for_test(
            &deps,
            task.clone(),
            vec!["DIFF".into()],
            graph.id.clone(),
        )
        .await;
        handle.await.unwrap();

        assert!(
            prompts.prompts.lock().unwrap().is_empty(),
            "a durable diagnostic failure during resolution must stop before prompt"
        );
        let record = store.get(&task).await.unwrap().unwrap();
        assert_eq!(record.status, TaskRecordStatus::Failed);
        let journal = store.journal_from(&task, -1).await.unwrap();
        assert!(journal.iter().all(|event| {
            !matches!(
                &event.kind,
                bridge_core::orch::OrchEventKind::Progress { progress }
                    if progress.diagnostic_event().is_some()
            )
        }));
        assert!(
            journal.iter().any(|event| matches!(
                event.kind,
                bridge_core::orch::OrchEventKind::Terminal { .. }
            )),
            "the failed task still receives one durable terminal"
        );
    }

    #[tokio::test]
    async fn detached_missing_task_row_never_constructs_journal_authority_or_prompts() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("t-detached-missing-row").unwrap();
        let graph = single_retry_graph();
        let prompts = Arc::new(PromptRec::default());
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: Some(Arc::new(WorkflowExecutor::new(Arc::new(
                RecordingRegistry {
                    synth: prompts.clone(),
                },
            )))),
            workflows: Arc::new(HashMap::from([(graph.id.clone(), graph.clone())])),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: None,
            workflow_admission: None,
        };

        let handle = spawn_detached_workflow_for_test(
            &deps,
            task.clone(),
            vec!["DIFF".into()],
            graph.id.clone(),
        )
        .await;
        handle.await.unwrap();

        assert!(prompts.prompts.lock().unwrap().is_empty());
        assert!(store.get(&task).await.unwrap().is_none());
        assert!(deps.progress_hubs.lock().await.is_empty());
    }

    #[tokio::test]
    async fn detached_resume_turn_persists_task_id() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let turnlog = turn_log_observer(store.clone());
        let graph = single_retry_graph();
        let deps = detached_deps_with_observer(store.clone(), turnlog.clone(), graph.clone());
        let task = create_resumable_task(
            &store,
            TaskRecord {
                workflow_spec_json: Some(encode_workflow_spec(&graph)),
                ..make_task_record("placeholder")
            },
        )
        .await;

        resume_working_tasks(&deps, 1).await;

        let rows = wait_turn_rows_for_task(&store, &task).await;
        assert!(rows.iter().all(|row| row.task_id == Some(task.clone())));
    }

    #[tokio::test]
    async fn resume_working_task_synth_sees_checkpointed_member_usage() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let graph = panel_graph();
        let task = create_resumable_task(
            &store,
            TaskRecord {
                workflow: "panel".into(),
                workflow_spec_json: Some(encode_workflow_spec(&graph)),
                ..make_task_record("placeholder")
            },
        )
        .await;

        let op = OperationId::parse(format!("op-{}", task.as_str())).unwrap();
        let codex = NodeId::parse("codex").unwrap();
        let claude = NodeId::parse("claude").unwrap();
        let codex_usage = UsageSnapshot {
            used: Some(15071),
            size: Some(258400),
            cost: None,
            terminal: None,
            at_ms: 10,
        };
        let claude_usage = UsageSnapshot {
            used: Some(42),
            size: Some(100),
            cost: None,
            terminal: None,
            at_ms: 11,
        };
        store
            .put_node_checkpoint_sequenced(
                &task,
                &codex,
                &op,
                "CODEX_REVIEW",
                true,
                2,
                Some(&codex_usage),
            )
            .await
            .unwrap();
        store
            .put_node_checkpoint_sequenced(
                &task,
                &claude,
                &op,
                "CLAUDE_REVIEW",
                true,
                3,
                Some(&claude_usage),
            )
            .await
            .unwrap();

        let synth = Arc::new(PromptRec::default());
        let executor = Arc::new(WorkflowExecutor::new(Arc::new(RecordingRegistry {
            synth: synth.clone(),
        })));
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: Some(executor),
            workflows: Arc::new(HashMap::new()),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: None,
            workflow_admission: None,
        };

        resume_working_tasks(&deps, 1).await;

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if !synth.prompts.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("resumed synth prompt was recorded");

        let prompts = synth.prompts.lock().unwrap();
        let prompt = &prompts[0];
        assert!(
            prompt.contains("| codex | 15071 | 258400 |"),
            "resumed synth costs table includes codex usage: {prompt}"
        );
        assert!(
            prompt.contains("| claude | 42 | 100 |"),
            "resumed synth costs table includes claude usage: {prompt}"
        );
    }

    #[tokio::test]
    async fn v2_committed_trigger_interrupts_without_claiming_a_successor() {
        use bridge_core::execution_policy::{
            ControlEventIdV1, ExecutionPolicyInvocationV1, FanOutPolicyNameV1, FanOutPolicyV1,
            LedgerAdmissionV1, NodeCleanupDispositionV1, NodeCleanupV1, NodePrimaryDispositionV1,
            NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1, WorkflowControlDefaultsV1,
        };
        use bridge_workflow::admission::{
            DirectWorkflowCheckoutPlannerV1, WorkflowAdmissionRequestV1, WorkflowAdmissionV1,
        };

        let prompts = Arc::new(PromptRec::default());
        let registry: Arc<dyn AgentRegistry> = Arc::new(RecordingRegistry {
            synth: prompts.clone(),
        });
        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("trigger-resume").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("root").unwrap(),
                    agent: AgentId::parse("synth").unwrap(),
                    prompt_template: "root {{input}}".into(),
                    inputs: Vec::new(),
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("synth").unwrap(),
                    agent: AgentId::parse("synth").unwrap(),
                    prompt_template: "synth {{root}}".into(),
                    inputs: vec![NodeId::parse("root").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: Some(WorkflowControlDefaultsV1 {
                fan_out: Some(FanOutPolicyV1::FailFast),
                ..WorkflowControlDefaultsV1::default()
            }),
        });
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let admission = Arc::new(WorkflowAdmissionV1::new(
            registry.clone(),
            Arc::new(DirectWorkflowCheckoutPlannerV1),
            bridge_core::SessionCwd::parse("/tmp").unwrap(),
            None,
        ));
        let authority = admission
            .freeze(WorkflowAdmissionRequestV1 {
                attempt_id: identity.attempt_id.clone(),
                graph: graph.clone(),
                requested_session_cwd: Some(bridge_core::SessionCwd::parse("/tmp").unwrap()),
                policy_invocation: ExecutionPolicyInvocationV1::default(),
                ledger_admission: LedgerAdmissionV1::DurablePrimaryTaskStore,
                r2f1b: None,
            })
            .await
            .unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        let store = Arc::new(MemoryTaskStore::new());
        store
            .create_with_attempt_locator(
                &TaskRecord {
                    id: task.clone(),
                    workflow: graph.id.as_str().into(),
                    workflow_spec_json: Some(
                        String::from_utf8(authority.run_spec.encode_snapshot_v2().unwrap())
                            .unwrap(),
                    ),
                    ..make_task_record(task.as_str())
                },
                &bridge_core::task_store::TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        let root = NodeId::parse("root").unwrap();
        let trigger = PolicyTriggerV1 {
            schema_version: 1,
            id: ControlEventIdV1::for_attempt(&identity.attempt_id, 0),
            node: PolicyNodeRefV1::from_node_id(0, root.as_str()),
            policy: FanOutPolicyNameV1::FailFast,
            grace_ms: None,
        };
        let terminal = NodeTerminalV1 {
            schema_version: 1,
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
        let terminal_json = String::from_utf8(terminal.encode_canonical().unwrap()).unwrap();
        let trigger_json = String::from_utf8(trigger.encode_canonical().unwrap()).unwrap();
        store
            .put_node_checkpoint_sequenced_v2(
                &task,
                &root,
                &OperationId::parse(format!("op-{}", task.as_str())).unwrap(),
                "root failed",
                false,
                2,
                None,
                &terminal_json,
                Some(&trigger_json),
            )
            .await
            .unwrap();
        let store_dyn: Arc<dyn TaskStore> = store.clone();
        let deps = DetachedDeps {
            task_store: store_dyn,
            executor: Some(Arc::new(WorkflowExecutor::new(registry))),
            workflows: Arc::new(HashMap::new()),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: None,
            workflow_admission: Some(admission),
        };

        let record = store.get(&task).await.unwrap().unwrap();
        resume_one_working_task(&deps, &record, 1).await;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let settled = loop {
            let record = store.get(&task).await.unwrap().unwrap();
            if record.status.is_terminal() {
                break record;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "resume did not settle"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };

        assert_eq!(settled.status, TaskRecordStatus::Interrupted);
        assert_eq!(settled.resume_attempts, 0);
        assert!(prompts.prompts.lock().unwrap().is_empty());
        assert_eq!(
            store
                .get_attempt_locator(&task)
                .await
                .unwrap()
                .unwrap()
                .identity,
            identity
        );
        assert_eq!(
            store
                .workflow_task_evidence(&task)
                .await
                .unwrap()
                .policy_trigger_json
                .as_deref(),
            Some(trigger_json.as_str())
        );
    }

    #[tokio::test]
    async fn v2_terminal_reconciliation_rejects_uncommitted_trigger_reference() {
        use bridge_core::execution_policy::{
            ControlEventIdV1, ExecutionPolicyInvocationV1, FanOutPolicyV1, LedgerAdmissionV1,
            NodeCleanupDispositionV1, NodeCleanupV1, NodePrimaryDispositionV1, NodeTerminalV1,
            WorkflowControlDefaultsV1,
        };
        use bridge_workflow::admission::{
            DirectWorkflowCheckoutPlannerV1, WorkflowAdmissionRequestV1, WorkflowAdmissionV1,
        };

        let prompts = Arc::new(PromptRec::default());
        let registry: Arc<dyn AgentRegistry> = Arc::new(RecordingRegistry {
            synth: prompts.clone(),
        });
        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("trigger-reconcile").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: NodeId::parse("only").unwrap(),
                agent: AgentId::parse("synth").unwrap(),
                prompt_template: "only {{input}}".into(),
                inputs: Vec::new(),
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: Some(WorkflowControlDefaultsV1 {
                fan_out: Some(FanOutPolicyV1::FailFast),
                ..WorkflowControlDefaultsV1::default()
            }),
        });
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let admission = Arc::new(WorkflowAdmissionV1::new(
            registry,
            Arc::new(DirectWorkflowCheckoutPlannerV1),
            bridge_core::SessionCwd::parse("/tmp").unwrap(),
            None,
        ));
        let authority = admission
            .freeze(WorkflowAdmissionRequestV1 {
                attempt_id: identity.attempt_id.clone(),
                graph: graph.clone(),
                requested_session_cwd: Some(bridge_core::SessionCwd::parse("/tmp").unwrap()),
                policy_invocation: ExecutionPolicyInvocationV1::default(),
                ledger_admission: LedgerAdmissionV1::DurablePrimaryTaskStore,
                r2f1b: None,
            })
            .await
            .unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        let store = Arc::new(MemoryTaskStore::new());
        store
            .create_with_attempt_locator(
                &TaskRecord {
                    id: task.clone(),
                    workflow: graph.id.as_str().into(),
                    workflow_spec_json: Some(
                        String::from_utf8(authority.run_spec.encode_snapshot_v2().unwrap())
                            .unwrap(),
                    ),
                    ..make_task_record(task.as_str())
                },
                &bridge_core::task_store::TaskAttemptLocator {
                    identity: identity.clone(),
                    telemetry_unavailable: None,
                },
            )
            .await
            .unwrap();
        let node = NodeId::parse("only").unwrap();
        let terminal = NodeTerminalV1 {
            schema_version: 1,
            primary: NodePrimaryDispositionV1::Failed,
            cleanup: NodeCleanupV1 {
                disposition: NodeCleanupDispositionV1::Complete,
                duration_ms: 1,
            },
            cause: None,
            prompt_may_have_been_accepted: true,
            degraded_ancestry: false,
            policy_trigger_id: Some(ControlEventIdV1::for_attempt(&identity.attempt_id, 0)),
        };
        let terminal_json = String::from_utf8(terminal.encode_canonical().unwrap()).unwrap();
        store
            .put_node_checkpoint_sequenced_v2(
                &task,
                &node,
                &OperationId::parse(format!("op-{}", task.as_str())).unwrap(),
                "only failed",
                false,
                2,
                None,
                &terminal_json,
                None,
            )
            .await
            .unwrap();
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: None,
            workflows: Arc::new(HashMap::new()),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: None,
            workflow_admission: Some(admission),
        };

        assert!(
            !reconcile_terminal_checkpoints(&deps).await,
            "a terminal trigger reference without the atomically committed task trigger must fail closed"
        );
        assert_eq!(
            store.get(&task).await.unwrap().unwrap().status,
            TaskRecordStatus::Working
        );
        assert!(prompts.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn late_recovery_refusal_preserves_memory_terminal_projection() {
        for status in [
            TaskRecordStatus::Completed,
            TaskRecordStatus::Failed,
            TaskRecordStatus::Canceled,
            TaskRecordStatus::Interrupted,
        ] {
            let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
            let record = make_task_record("late-recovery-refusal");
            store.create(&record).await.unwrap();
            let hubs = Arc::new(Mutex::new(HashMap::new()));
            // Recovery observed Working, but another finalizer won before its
            // refusal publication. Exercise the actual finalization boundary.
            finalize_detached(
                &store,
                &hubs,
                &record.id,
                status,
                (status == TaskRecordStatus::Completed).then_some("answer"),
                (status != TaskRecordStatus::Completed).then_some("prior terminal"),
                None,
            )
            .await
            .unwrap();
            let before = store.get(&record.id).await.unwrap();
            let outcome = store.workflow_task_evidence(&record.id).await.unwrap();
            let journal =
                serde_json::to_value(store.journal_from(&record.id, -1).await.unwrap()).unwrap();
            assert!(finalize_detached(
                &store,
                &hubs,
                &record.id,
                TaskRecordStatus::Interrupted,
                None,
                Some("late refusal"),
                None,
            )
            .await
            .is_err());
            assert_eq!(store.get(&record.id).await.unwrap(), before);
            assert_eq!(
                store.workflow_task_evidence(&record.id).await.unwrap(),
                outcome
            );
            assert_eq!(
                serde_json::to_value(store.journal_from(&record.id, -1).await.unwrap()).unwrap(),
                journal
            );
        }
    }

    #[tokio::test]
    async fn working_task_without_checkpoint_reruns_on_resume() {
        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let graph = single_retry_graph();
        let task = create_resumable_task(
            &store,
            TaskRecord {
                workflow: "retry-resume".into(),
                workflow_spec_json: Some(encode_workflow_spec(&graph)),
                ..make_task_record("placeholder")
            },
        )
        .await;

        let synth = Arc::new(PromptRec::default());
        let executor = Arc::new(WorkflowExecutor::new(Arc::new(RecordingRegistry {
            synth: synth.clone(),
        })));
        let deps = DetachedDeps {
            task_store: store.clone(),
            executor: Some(executor),
            workflows: Arc::new(HashMap::new()),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(100)),
            observer: Arc::new(NoopObserver),
            workflow_history: None,
            workflow_admission: None,
        };

        resume_working_tasks(&deps, 1).await;

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let cps = store.node_checkpoints(&task).await.unwrap();
                if !cps.is_empty() {
                    return cps;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("resume should re-run and checkpoint the uncheckpointed retry node");

        // Clone the prompts out of the std MutexGuard in a scope so the guard is dropped before any
        // await below (clippy await_holding_lock doesn't honor an explicit drop()).
        let prompts: Vec<String> = { synth.prompts.lock().unwrap().clone() };
        assert_eq!(
            prompts.len(),
            1,
            "resume should invoke the node prompt once"
        );
        assert!(
            prompts[0].contains("resume DIFF"),
            "resumed prompt should use the original task input: {}",
            prompts[0]
        );

        let checkpoints = store.node_checkpoints(&task).await.unwrap();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0].0.as_str(), "only");
        assert_eq!(checkpoints[0].1, "FINAL");
        assert!(checkpoints[0].2);
    }
}

#[cfg(test)]
mod frame_tests {
    // Ported with the move (s8 T3 controller fix): these 3 frame/hub tests were dropped
    // when the reattach DTOs moved here from bridge-a2a-inbound; they guard the LOCKED SSE
    // wire contract (the top-level `kind` discriminator + `tool_kind`/`content_preview` rename).
    use super::*;
    use bridge_core::orch::{ContentSummary, OrchEventKind};

    // s8 T9 (non-divergence): the workflow-spec snapshot has ONE construction site
    // (`encode_workflow_spec`) shared by `Coordinator::run_workflow` and the A2A unary Workflow
    // arm, and it round-trips through the resume-path `WorkflowSpecEnvelope` at the supported
    // version. If these ever drift, a detached task submitted on one surface can't be resumed.
    #[test]
    fn legacy_workflow_spec_envelope_round_trips_at_v1() {
        use bridge_core::ids::{AgentId, NodeId, WorkflowId};
        use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};
        let graph = WorkflowGraph {
            id: WorkflowId::parse("code-review").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: NodeId::parse("only").unwrap(),
                agent: AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".into(),
                inputs: Vec::new(),
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        };
        let json = encode_workflow_spec(&graph);
        let env: WorkflowSpecEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(env.v, LEGACY_SNAPSHOT_VERSION);
        assert_eq!(env.graph.id.as_str(), "code-review");
        assert_eq!(env.graph.nodes.len(), 1);
    }

    #[test]
    fn workflow_spec_node_ids_reads_persisted_snapshot() {
        use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};
        let graph = WorkflowGraph {
            id: bridge_core::ids::WorkflowId::parse("code-review").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: bridge_core::ids::NodeId::parse("reviewer").unwrap(),
                    agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: Vec::new(),
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: bridge_core::ids::NodeId::parse("synth").unwrap(),
                    agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                    prompt_template: "{{reviewer}}".into(),
                    inputs: vec![bridge_core::ids::NodeId::parse("reviewer").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        };
        let json = encode_workflow_spec(&graph);

        let nodes = workflow_spec_node_ids(&json).unwrap();

        assert_eq!(
            nodes.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
            vec!["reviewer", "synth"]
        );
    }

    #[test]
    fn workflow_spec_node_ids_rejects_bad_snapshot() {
        // A corrupt stored snapshot (bad node id, unknown version, non-JSON) is a
        // StoreFailure, never a client InvalidRequest.
        assert!(matches!(
            workflow_spec_node_ids(
                r#"{"v":1,"graph":{"id":"w","nodes":[{"id":"BAD","agent":"codex","prompt_template":"","inputs":[]}]}}"#
            ),
            Err(bridge_core::error::BridgeError::StoreFailure)
        ));
        assert!(workflow_spec_node_ids(r#"{"v":999,"graph":{"id":"w","nodes":[]}}"#).is_err());
        assert!(workflow_spec_node_ids("not json").is_err());
    }

    #[tokio::test]
    async fn hub_delivers_published_frame_to_active_subscriber() {
        let hub = TaskProgressHub::new();
        let mut rx = hub.subscribe();
        hub.publish(WorkflowProgressFrame {
            v: 1,
            seq: 5,
            phase: Phase::Live,
            kind: FrameKind::NodeFinished {
                node: "a".into(),
                ok: true,
                output: "o".into(),
                usage: None,
                terminal_json: None,
                policy_trigger_json: None,
            },
        });
        let f = rx.recv().await.unwrap();
        assert_eq!(f.seq, 5);
    }

    #[test]
    fn frame_serializes_with_top_level_kind_discriminator() {
        // Lock the SSE wire contract: the FrameKind tag lands at the TOP level
        // (no `kind.kind` nesting), and variant fields are flattened up.
        let frame = WorkflowProgressFrame {
            v: 1,
            seq: 5,
            phase: Phase::Snapshot,
            kind: FrameKind::NodeFinished {
                node: "synth".into(),
                ok: true,
                output: "done".into(),
                usage: None,
                terminal_json: None,
                policy_trigger_json: None,
            },
        };
        let val: serde_json::Value = serde_json::to_value(&frame).unwrap();
        assert_eq!(val["v"], 1);
        assert_eq!(val["seq"], 5);
        assert_eq!(val["phase"], "snapshot");
        assert_eq!(val["kind"], "node_finished"); // top-level discriminator, not nested
        assert_eq!(val["node"], "synth");
        assert_eq!(val["ok"], true);
        assert_eq!(val["output"], "done");
        // SnapshotComplete is a bare discriminator with no extra fields.
        let sentinel = WorkflowProgressFrame {
            v: 1,
            seq: 9,
            phase: Phase::Snapshot,
            kind: FrameKind::SnapshotComplete,
        };
        let sv: serde_json::Value = serde_json::to_value(&sentinel).unwrap();
        assert_eq!(sv["kind"], "snapshot_complete");
    }

    #[test]
    fn project_orch_frame_rich() {
        let f = project_orch_frame(
            &OrchEventKind::ToolCall {
                tool_call_id: "t1".into(),
                title: "x".into(),
                kind: "read".into(),
                status: "completed".into(),
                locations: vec![],
                content: Some(ContentSummary {
                    item_count: 1,
                    preview: "p".into(),
                }),
            },
            Phase::Live,
            5,
        )
        .unwrap();
        let j = serde_json::to_value(&f).unwrap();
        assert_eq!(j["kind"], "tool_call");
        assert_eq!(j["tool_kind"], "read");
        assert_eq!(j["content_preview"], "p");
        assert_eq!(f.seq, 5);
        let pf =
            project_orch_frame(&OrchEventKind::Plan { entries: vec![] }, Phase::Live, 6).unwrap();
        assert!(matches!(pf.kind, FrameKind::Plan { .. }));
    }

    #[test]
    fn diagnostic_progress_is_journal_only_and_projection_is_total() {
        use bridge_core::diagnostics::{
            DiagnosticEvent, DiagnosticPhase, DiagnosticRedactor, PersistedPhaseTransition,
            PersistedPhaseTransitionInput, PhaseStatus,
        };

        let diagnostic = DiagnosticEvent::new(
            PersistedPhaseTransition::build(
                PersistedPhaseTransitionInput {
                    phase: DiagnosticPhase::Initialize,
                    status: PhaseStatus::Started,
                    at_ms: 42,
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
        let progress = OrchEventKind::Progress {
            progress: bridge_core::orch::ProgressPayload::diagnostic(diagnostic),
        };

        assert!(project_orch_frame(&progress, Phase::Live, 1).is_none());
        assert!(project_orch_frame(&progress, Phase::Snapshot, 1).is_none());

        let node = project_orch_frame(
            &OrchEventKind::NodeStarted {
                node: "next".into(),
                selection: None,
            },
            Phase::Live,
            2,
        )
        .unwrap();
        assert!(matches!(node.kind, FrameKind::NodeStarted { .. }));

        let terminal = project_orch_frame(
            &OrchEventKind::Terminal {
                status: TerminalStatus::Completed,
                output: "done".into(),
            },
            Phase::Live,
            3,
        )
        .unwrap();
        assert!(matches!(
            terminal.kind,
            FrameKind::Terminal {
                outcome: TerminalOutcome::Completed,
                ..
            }
        ));
    }

    #[test]
    fn node_finished_sse_frame_serializes_partial_usage_under_served_terminal_key() {
        let partial = bridge_core::orch::UsageSnapshot {
            terminal: Some(bridge_core::orch::TerminalUsage {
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
        let event = OrchEventKind::NodeFinished {
            node: "n".into(),
            ok: true,
            output: "ok".into(),
            usage: Some(partial),
            terminal_json: None,
            policy_trigger_json: None,
        };
        for phase in [Phase::Live, Phase::Snapshot] {
            let frame = project_orch_frame(&event, phase, 5).unwrap();
            let wire = serde_json::to_value(&frame).unwrap();
            assert_eq!(wire["usage"]["terminal"]["totalTokens"], 321);
            assert_eq!(wire["usage"]["terminal"]["outputTokens"], 21);
            assert!(wire["usage"]["terminal"].get("inputTokens").is_none());
            assert!(wire["usage"].get("terminal_partial").is_none());
        }
    }
}
