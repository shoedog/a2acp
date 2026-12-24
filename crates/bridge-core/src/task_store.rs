//! Durable task control-plane port: persists a detached workflow run's status
//! and final result. Separate from `SessionStore` (ephemeral routing state) by
//! responsibility. Timestamps are passed IN — the core forbids `Date::now`.

pub use crate::accounting::{UsageAttemptV1, UsageQueryV1, UsageSummaryV1};
use crate::error::BridgeError;
use crate::harvest::{
    HarvestAuditBundleV1, HarvestAuditCommit, HarvestAuditStore, HarvestAuditStoreError,
    HarvestRawRecordV1, HarvestSanitizationDecisionV1,
};
use crate::ids::{AttemptId, BatchId, ContextId, NodeId, OperationId, TaskId, TurnId};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Workflow fallback durability, unused by production execution until C2c2.
/// A fence records uncertainty BEFORE polling; only Polled affirms dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CandidatePhaseV1 {
    Preparing,
    Prepared,
    PollFenced,
    Polled,
}
impl CandidatePhaseV1 {
    pub fn dispatched(self) -> bool {
        self == Self::Polled
    }
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateRejectionV1 {
    /// Bounded, redacted diagnostic; accounting rows do not retain this failure.
    pub diagnostic: Box<crate::diagnostics::FailureDiagnostic>,
    pub non_acceptance: bool,
    pub no_effects: bool,
    pub cleanup_complete: bool,
    /// A separate, already redacted storage error; never replaces the primary.
    pub persistence_error: Option<crate::execution_policy::BoundedReasonV1>,
    pub canceled: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateVisitV1 {
    /// Zero is the source; successors retain their original chain ordinal + 1.
    pub position: usize,
    pub accounting_id: String,
    pub owner: crate::ids::AttemptIdentity,
    pub cold_context: ContextId,
    pub phase: CandidatePhaseV1,
    pub rejection: Option<CandidateRejectionV1>,
}
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateOutputV1 {
    pub output: String,
    pub ok: bool,
    pub usage: Option<crate::orch::UsageSnapshot>,
}
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateProgressV1 {
    pub schema_version: u16,
    pub chains: Vec<crate::routing::FrozenFallbackChainV1>,
    pub source: crate::routing::FallbackCandidateV1,
    pub scope: Vec<crate::fs_custody::DirectoryIdentityV1>,
    pub selected_chain: Option<usize>,
    pub retries_consumed: u32,
    pub visits: Vec<CandidateVisitV1>,
    pub terminal: Option<CandidateOutputV1>,
}

/// Only Applied grants permission to prepare a newly appended visit. A replay
/// acknowledges durable state but must never repeat its external effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidatePublicationV1 {
    Applied,
    Replayed,
}

pub const RETENTION_NEVER_ELIGIBLE_MS: i64 = i64::MAX;

pub type PersistenceClock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn system_wall_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(RETENTION_NEVER_ELIGIBLE_MS)
}

pub fn valid_retention_wall_ms(ms: i64) -> bool {
    ms > 0 && ms < RETENTION_NEVER_ELIGIBLE_MS
}

pub fn durable_retention_ms(ms: i64) -> i64 {
    if valid_retention_wall_ms(ms) {
        ms
    } else {
        RETENTION_NEVER_ELIGIBLE_MS
    }
}

/// Durable status of a detached task. `Interrupted` is distinct from `Failed`
/// (a crash mid-run, swept on the next boot) so triage can tell them apart; the
/// A2A wire collapses it to `failed` (see the inbound server).
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskRecordStatus {
    Working,
    Completed,
    Failed,
    Canceled,
    Interrupted,
}

impl TaskRecordStatus {
    /// Lowercase wire/storage token.
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskRecordStatus::Working => "working",
            TaskRecordStatus::Completed => "completed",
            TaskRecordStatus::Failed => "failed",
            TaskRecordStatus::Canceled => "canceled",
            TaskRecordStatus::Interrupted => "interrupted",
        }
    }
    /// Parse a stored token; unknown → None.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "working" => Some(TaskRecordStatus::Working),
            "completed" => Some(TaskRecordStatus::Completed),
            "failed" => Some(TaskRecordStatus::Failed),
            "canceled" => Some(TaskRecordStatus::Canceled),
            "interrupted" => Some(TaskRecordStatus::Interrupted),
            _ => None,
        }
    }
    pub fn is_terminal(&self) -> bool {
        !matches!(self, TaskRecordStatus::Working)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchStatus {
    Working,
    Completed,
    Canceling,
    Canceled,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BatchItem {
    pub item_id: String,
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
}

#[derive(Clone, Debug)]
pub struct BatchRecord {
    pub id: crate::ids::BatchId,
    pub workflow: String,
    pub concurrency: u32,
    pub total: u32,
    pub status: BatchStatus,
    pub items_json: String,
    pub error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct BatchChildAttempt {
    pub item_id: String,
    pub task_id: crate::ids::TaskId,
    pub status: TaskRecordStatus,
    pub execution_id: crate::ids::ExecutionId,
    pub attempt_id: crate::ids::AttemptId,
    pub attempt_ordinal: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_attempt_id: Option<crate::ids::AttemptId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_unavailable: Option<crate::workflow_history::LedgerUnavailableReason>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct BatchSummary {
    pub id: crate::ids::BatchId,
    pub workflow: String,
    pub status: BatchStatus,
    pub total: u32,
    pub ok: u32,
    pub failed: u32,
    pub canceled: u32,
    pub running: u32,
    pub pending: u32,
    pub children: Vec<(String, crate::ids::TaskId, TaskRecordStatus)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_attempts: Vec<BatchChildAttempt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildClaim {
    Created,
    ExistingWorking,
    ExistingTerminal,
}

pub fn terminal_status_from_record(s: &TaskRecordStatus) -> crate::orch::TerminalStatus {
    use crate::orch::TerminalStatus;
    match s {
        TaskRecordStatus::Completed => TerminalStatus::Completed,
        TaskRecordStatus::Canceled => TerminalStatus::Canceled,
        other => TerminalStatus::Failed {
            reason: other.as_str().to_string(),
        },
    }
}

pub fn turn_log_outcome_strings(
    outcome: &crate::ports::TurnOutcome,
) -> (&'static str, Option<&'static str>) {
    use crate::ports::{FailureClass, TurnOutcome};
    match outcome {
        TurnOutcome::Success => ("success", None),
        TurnOutcome::Canceled => ("canceled", None),
        TurnOutcome::Failed(FailureClass::AgentCrashed) => ("failed", Some("agent_crashed")),
        TurnOutcome::Failed(FailureClass::TimedOut) => ("failed", Some("timed_out")),
        TurnOutcome::Failed(FailureClass::Overloaded) => ("failed", Some("overloaded")),
        TurnOutcome::Failed(FailureClass::Config) => ("failed", Some("config")),
        TurnOutcome::Failed(FailureClass::Transport) => ("failed", Some("transport")),
        TurnOutcome::Failed(FailureClass::Other) => ("failed", Some("other")),
    }
}

/// One durable task row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRecord {
    pub id: TaskId,
    pub workflow: String,
    pub status: TaskRecordStatus,
    pub result: Option<String>,
    pub error: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub last_artifact_ms: Option<i64>,
    /// The raw input text submitted with this task (needed for crash-resume replay).
    pub input: String,
    /// JSON-serialized workflow spec snapshot at submit time (crash-resume needs the
    /// exact graph that was running, not the live on-disk spec which may have changed).
    pub workflow_spec_json: Option<String>,
    /// Number of resume attempts consumed so far; used by `claim_resume_attempt`.
    pub resume_attempts: u32,
    /// Per-request working directory at detached-submit time (Task 8/9 of the
    /// session_cwd increment). `None` means no cwd override was requested. Stored
    /// in its OWN `tasks` column (NOT in the `workflow_spec_json` envelope) so it
    /// is independently accessible without deserializing the snapshot.
    pub session_cwd: Option<String>,
    pub batch_id: Option<crate::ids::BatchId>,
    pub item_id: Option<String>,
    pub artifacts_purged_at: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct TurnLogFinished {
    pub ctx: crate::ports::TurnContext,
    pub started_ms: i64,
    pub completed_ms: i64,
    pub latency: Duration,
    pub ttft: Option<Duration>,
    pub outcome: crate::ports::TurnOutcome,
}

#[derive(Clone, Debug)]
pub struct TurnLogFinalized {
    pub ctx: crate::ports::TurnContext,
    pub finalization: TurnUsageFinalization,
}

#[derive(Clone, Debug)]
pub enum TurnUsageFinalization {
    Usage(crate::orch::UsageSnapshot),
    NoUsage,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TurnLogRow {
    pub turn_id: TurnId,
    pub session_id: ContextId,
    pub task_id: Option<TaskId>,
    pub workflow: Option<String>,
    pub node: Option<String>,
    pub attempt: u32,
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub prompt_id: Option<String>,
    pub started_ms: Option<i64>,
    pub completed_ms: Option<i64>,
    pub latency_ms: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub outcome: Option<String>,
    pub failure_class: Option<String>,
    pub total_tokens: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub thought_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub cost_amount: Option<f64>,
    pub cost_currency: Option<String>,
    pub traceparent: Option<crate::ports::TraceParent>,
    pub usage_finalized_ms: Option<i64>,
    pub usage_finalization_kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeArtifactMeta {
    pub node: NodeId,
    pub finished: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NodeCheckpointOutput {
    Found {
        output: String,
        ok: bool,
        usage: Option<crate::orch::UsageSnapshot>,
        bytes: u64,
    },
    TooLarge {
        bytes: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct NodeTerminalEvidenceV1 {
    pub node: NodeId,
    pub terminal_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct NodeTerminalEvidenceV3 {
    pub node: NodeId,
    pub primary_json: String,
    pub cleanup_json: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkflowTaskEvidenceV1 {
    pub workflow_outcome: Option<crate::execution_policy::WorkflowDurableOutcomeV1>,
    pub policy_trigger_json: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskUsageAgg {
    pub rows: u64,
    pub total_tokens: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub thought_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub cost: Option<crate::orch::UsageCost>,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalRead {
    Body {
        jsonl: String,
        events: u64,
        bytes: u64,
    },
    TooLarge {
        events: u64,
        bytes: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaskAttemptLocator {
    pub identity: crate::ids::AttemptIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_unavailable: Option<crate::workflow_history::LedgerUnavailableReason>,
}

/// A terminal task row whose public projection is deliberately withheld until
/// the exact attempt summary or its bounded telemetry-unavailable marker is
/// durable. `terminal` is the immutable evidence that must be replayed after a
/// restart; callers must never regenerate it from a new wall clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTerminalProjection {
    pub task: TaskRecord,
    pub attempt_id: crate::ids::AttemptId,
    pub terminal_seq: i64,
    pub terminal: crate::workflow_history::AttemptTerminal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtomicV3AdmissionMarker {
    pub workflow_snapshot_json: String,
    pub roster_json: String,
}

pub fn validate_atomic_v3_admission_marker(
    rec: &TaskRecord,
    locator: &TaskAttemptLocator,
    reservation: &crate::workflow_history::AttemptReservationV3,
) -> Result<AtomicV3AdmissionMarker, BridgeError> {
    let snapshot_json = rec
        .workflow_spec_json
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or(BridgeError::StoreFailure)?;
    let snapshot = crate::run_spec::WorkflowSnapshotV3::decode(snapshot_json.as_bytes())
        .map_err(|_| BridgeError::StoreFailure)?;
    let controls_json = String::from_utf8(
        snapshot
            .delivery_spec
            .controls
            .encode_canonical()
            .map_err(|_| BridgeError::StoreFailure)?,
    )
    .map_err(|_| BridgeError::StoreFailure)?;
    let mut graph_nodes = snapshot
        .delivery_spec
        .graph
        .nodes
        .iter()
        .map(|node| node.id.clone())
        .collect::<Vec<_>>();
    graph_nodes.sort();
    let reservation_nodes = reservation
        .nodes
        .iter()
        .map(|node| node.node.clone())
        .collect::<Vec<_>>();
    let reservation_ordinals_match = reservation
        .nodes
        .iter()
        .enumerate()
        .all(|(ordinal, node)| u32::try_from(ordinal).ok() == Some(node.sorted_ordinal));

    if snapshot.digest().map_err(|_| BridgeError::StoreFailure)?
        != reservation.workflow_snapshot_digest
        || snapshot.attempt != locator.identity
        || snapshot.delivery_spec.attempt_id != locator.identity.attempt_id
        || snapshot.predecessor_snapshot_digest.is_some()
        || snapshot.r2f1b.activation
            != crate::execution_policy::DeadlineActivationV2::AutomaticR2f1b
        || snapshot.delivery_spec.graph.id.as_str() != rec.workflow.as_str()
        || snapshot.delivery_spec.controls_fingerprint != reservation.controls_fingerprint
        || controls_json != reservation.controls_json
        || snapshot
            .workload_identity()
            .map_err(|_| BridgeError::StoreFailure)?
            != reservation.reservation.workload_fingerprint
        || !locator.belongs_to(&rec.id)
        || locator.telemetry_unavailable.is_some()
        || reservation.reservation.task_id.as_ref() != Some(&rec.id)
        || reservation.reservation.workflow != rec.workflow
        || reservation.reservation.identity != locator.identity
        || locator.identity.ordinal != 0
        || locator.identity.parent_attempt_id.is_some()
        || usize::try_from(reservation.expected_node_count).ok() != Some(graph_nodes.len())
        || graph_nodes != reservation_nodes
        || !reservation_ordinals_match
        || reservation.validate().is_err()
    {
        return Err(BridgeError::StoreFailure);
    }

    Ok(AtomicV3AdmissionMarker {
        workflow_snapshot_json: snapshot_json.to_owned(),
        roster_json: atomic_v3_roster_json(reservation)?,
    })
}

pub fn atomic_v3_roster_json(
    reservation: &crate::workflow_history::AttemptReservationV3,
) -> Result<String, BridgeError> {
    let roster = reservation
        .nodes
        .iter()
        .map(|node| {
            (
                node.node.as_str().to_owned(),
                node.resource_flight_id.as_str().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&roster).map_err(|_| BridgeError::StoreFailure)
}

impl TaskAttemptLocator {
    pub fn belongs_to(&self, task: &TaskId) -> bool {
        self.identity.execution_id.as_str() == task.as_str()
    }

    pub fn is_direct_successor_of(&self, prior: &Self) -> bool {
        self.telemetry_unavailable.is_none()
            && self.identity.execution_id == prior.identity.execution_id
            && prior.identity.ordinal.checked_add(1) == Some(self.identity.ordinal)
            && self.identity.parent_attempt_id.as_ref() == Some(&prior.identity.attempt_id)
            && self.identity.attempt_id != prior.identity.attempt_id
    }
}

/// Outcome of a `claim_resume_attempt` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeClaim {
    /// The attempt was granted; `attempt` is the new (incremented) count.
    Resumable { attempt: u32 },
    /// The cap has been reached; this task must be marked `Interrupted` instead.
    Exhausted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetachedTerminalCas {
    Applied { seq: i64 },
    Replayed { seq: i64 },
    Conflict,
}

/// Recovery belongs to one open store. A fresh scan of a live successor
/// must not count as a new crash. Reopening the store resets this state.
#[derive(Default, Debug)]
pub struct RecoveryFence {
    /// Serialize history reconciliation against direct library claims.
    pub boot: tokio::sync::Mutex<bool>,
    claimed: Mutex<std::collections::HashMap<TaskId, AttemptId>>,
}

impl RecoveryFence {
    pub fn claimed(&self, task: &TaskId) -> bool {
        self.claimed.lock().unwrap().contains_key(task)
    }

    /// Called under the same store lock as the durable claim.
    pub fn mark_claimed(&self, task: &TaskId, attempt: &AttemptId) {
        self.claimed
            .lock()
            .unwrap()
            .insert(task.clone(), attempt.clone());
    }

    pub fn claimed_attempts(&self) -> Vec<AttemptId> {
        self.claimed.lock().unwrap().values().cloned().collect()
    }
}

#[async_trait::async_trait]
pub trait TaskStore: HarvestAuditStore + Send + Sync {
    fn recovery_fence(&self) -> Option<&RecoveryFence> {
        None
    }

    /// Compare the original Working generation as well as the locator read
    /// during classification. Unsupported stores must not emulate this by get.
    async fn claim_recovery_attempt(
        &self,
        _observed: &TaskRecord,
        _cap: u32,
        _now_ms: i64,
        _expected: &TaskAttemptLocator,
        _next: &TaskAttemptLocator,
    ) -> Result<ResumeClaim, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Publish only for the still-unclaimed Working generation. Losing scans
    /// cannot allocate a sequence, update evidence or touch a live hub.
    async fn set_recovery_terminal(
        &self,
        _observed: &TaskRecord,
        _operation_id: &OperationId,
        _status: TaskRecordStatus,
        _result: Option<&str>,
        _error: Option<&str>,
        _ts: i64,
    ) -> Result<i64, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Sole governed dispatch authority. Unsupported stores fail closed.
    async fn admit_usage_attempt_v1(
        &self,
        policy: Option<&crate::governance::BudgetPolicyV1>,
        _attempt: &crate::ids::AttemptId,
        _context: &crate::governance::BudgetContextV1,
        _candidate: &crate::governance::BudgetCandidateV1,
    ) -> crate::governance::BudgetAdmissionOutcomeV1 {
        use crate::governance::*;
        if policy.is_none() {
            BudgetAdmissionOutcomeV1::Ungoverned
        } else {
            BudgetAdmissionOutcomeV1::Refused(BudgetRefusalV1::new(
                BudgetRefusalReasonV1::UnsupportedRoute,
            ))
        }
    }
    async fn start_usage_attempt_v1(&self, _row: &UsageAttemptV1) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    async fn update_usage_attempt_v1(
        &self,
        _id: &str,
        _dispatched: bool,
        _usage: Option<crate::orch::UsageSnapshot>,
        _finalized: bool,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    async fn update_usage_attempt_with_resolved_model_v1(
        &self,
        id: &str,
        dispatched: bool,
        usage: Option<crate::orch::UsageSnapshot>,
        finalized: bool,
        _resolved_raw_model: Option<&str>,
    ) -> Result<(), BridgeError> {
        self.update_usage_attempt_v1(id, dispatched, usage, finalized)
            .await
    }
    /// Establish accounting coverage without reading or aggregating historical attempts.
    /// Stores that support governed direct execution must opt in; defaults fail closed.
    async fn ensure_usage_coverage_v1(&self) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    async fn usage_summary_v1(&self, _query: &UsageQueryV1) -> Result<UsageSummaryV1, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Freeze the policy-trigger durability lane this primary store can actually own.
    /// Ephemeral and compatibility stores default to the explicit offline-unavailable
    /// path; a durable implementation must opt in together with its atomic V2 writer.
    fn workflow_ledger_admission(&self) -> crate::execution_policy::LedgerAdmissionV1 {
        crate::execution_policy::LedgerAdmissionV1::HistoryLedgerUnavailable {
            reason: crate::execution_policy::BoundedLedgerReasonV1::Open,
        }
    }

    /// Non-clobbering INSERT. A duplicate id MUST return an error (NOT upsert),
    /// so a resubmit/colliding id can never overwrite a terminal result.
    async fn create(&self, rec: &TaskRecord) -> Result<(), BridgeError>;
    /// Atomically admit the primary task row and its initial attempt identity.
    /// Production stores override this so a task can never become observable
    /// without its locator, and an attempt collision cannot leave a partial row.
    async fn create_with_attempt_locator(
        &self,
        _rec: &TaskRecord,
        _locator: &TaskAttemptLocator,
    ) -> Result<(), BridgeError> {
        // There is no safe compatibility implementation for this method: a
        // two-call fallback can expose a primary row without its authoritative
        // locator when the second write fails. Implementations that support
        // served workflows must provide one atomic admission primitive.
        Err(BridgeError::StoreFailure)
    }
    async fn create_with_attempt_locator_and_v3_reservation(
        &self,
        _rec: &TaskRecord,
        _locator: &TaskAttemptLocator,
        _reservation: &crate::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    /// Set the terminal status + result/error on an existing row.
    async fn set_terminal(
        &self,
        id: &TaskId,
        status: TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        updated_ms: i64,
    ) -> Result<(), BridgeError>;
    async fn get(&self, id: &TaskId) -> Result<Option<TaskRecord>, BridgeError>;
    /// Persist the initial served attempt locator before provider work begins.
    /// This is create-only: replacing an existing lineage requires the atomic
    /// resume claim below.
    async fn put_attempt_locator(
        &self,
        _task: &TaskId,
        _locator: &TaskAttemptLocator,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    /// Attach a bounded telemetry failure to the exact current attempt without
    /// changing its identity or allowing a stale writer to rewrite new lineage.
    async fn mark_attempt_telemetry_unavailable(
        &self,
        _task: &TaskId,
        _attempt: &crate::ids::AttemptId,
        _reason: crate::workflow_history::LedgerUnavailableReason,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    /// Read the authoritative current attempt locator. Unsupported safety
    /// reads fail closed rather than fabricating absence.
    async fn get_attempt_locator(
        &self,
        _task: &TaskId,
    ) -> Result<Option<TaskAttemptLocator>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    /// Return exact attempts whose primary task is durably terminal and whose
    /// locator carries the authoritative bounded telemetry-unavailable marker.
    /// Boot reconciliation uses this set to avoid inventing a conflicting
    /// optional summary on this and every later restart.
    async fn terminal_attempts_with_telemetry_markers(
        &self,
    ) -> Result<Vec<crate::ids::AttemptId>, BridgeError> {
        // A served-workflow store must implement the durable scan. Silently
        // returning an empty set could overwrite marker-only evidence during
        // boot reconciliation.
        Err(BridgeError::StoreFailure)
    }
    /// Newest-first, capped at `limit`.
    async fn list(&self, limit: usize) -> Result<Vec<TaskRecord>, BridgeError>;
    /// Flip every `Working` row to `Interrupted`; returns the count flipped.
    async fn sweep_interrupted(&self, updated_ms: i64) -> Result<u64, BridgeError>;
    /// Atomically cancel a row ONLY if it is still `Working`; returns `true` if it
    /// flipped. This is the single-writer guard for `tasks/cancel`'s no-token path:
    /// the runner removes its cancel token only AFTER writing the terminal row, so a
    /// "no token" cancel must NOT unconditionally overwrite a terminal the runner
    /// just wrote — this conditional update no-ops on an already-terminal row.
    async fn cancel_if_working(&self, id: &TaskId, updated_ms: i64) -> Result<bool, BridgeError>;
    /// Persist a per-node output checkpoint for crash-resume.
    /// Each (task, node) is written at most once: a second write for the same
    /// pair is an error. The SQLite impl enforces this via the (task_id, node_id)
    /// primary key; the in-memory impl matches. The task id must already exist;
    /// writing a checkpoint for an unknown task returns an error.
    async fn put_node_checkpoint(
        &self,
        task: &TaskId,
        node: &NodeId,
        output: &str,
        ok: bool,
        ts: i64,
    ) -> Result<(), BridgeError>;
    /// Return all node checkpoints for a task as `(node_id, output, ok, usage)` tuples.
    async fn node_checkpoints(
        &self,
        task: &TaskId,
    ) -> Result<Vec<(NodeId, String, bool, Option<crate::orch::UsageSnapshot>)>, BridgeError>;
    /// Atomic poison-pill guard: if `resume_attempts < cap`, increments
    /// `resume_attempts` and returns `Resumable { attempt: new_count }`.
    /// If already `>= cap`, returns `Exhausted` without modifying the row.
    /// Missing task id returns an error.
    async fn claim_resume_attempt(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
    ) -> Result<ResumeClaim, BridgeError>;
    /// Atomically consume one resume slot and compare-and-swap the durable
    /// attempt locator. A crash can therefore observe either the old attempt
    /// with an unspent slot or the new attempt with a spent slot, never a
    /// consumed slot paired with reusable old lineage.
    async fn claim_resume_attempt_with_locator(
        &self,
        _task: &TaskId,
        _cap: u32,
        _now_ms: i64,
        _expected: &TaskAttemptLocator,
        _next: &TaskAttemptLocator,
    ) -> Result<ResumeClaim, BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    /// Return all rows whose status is `Working` (for the boot-time resume scan).
    async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError>;

    async fn upsert_turn_finished(&self, _row: &TurnLogFinished) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn finalize_turn_usage(&self, _row: &TurnLogFinalized) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn turn_log_rows(&self) -> Result<Vec<TurnLogRow>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn turn_log_row(&self, _turn_id: &TurnId) -> Result<Option<TurnLogRow>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn turn_log_rows_for_task(
        &self,
        _task: &TaskId,
        _limit: usize,
    ) -> Result<Vec<TurnLogRow>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn turn_log_usage_for_task(
        &self,
        _task: &TaskId,
    ) -> Result<Option<TaskUsageAgg>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn latest_turn_log_row_for_session(
        &self,
        _session: &ContextId,
    ) -> Result<Option<TurnLogRow>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn journal_jsonl_bounded(
        &self,
        _task: &TaskId,
        _max_events: usize,
        _max_bytes: usize,
    ) -> Result<JournalRead, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn node_checkpoint_nodes(&self, _task: &TaskId) -> Result<Vec<NodeId>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn node_checkpoint_output(
        &self,
        _task: &TaskId,
        _node: &NodeId,
        _max_bytes: usize,
    ) -> Result<Option<NodeCheckpointOutput>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn create_batch(&self, _rec: &BatchRecord) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    async fn get_batch(&self, _id: &BatchId) -> Result<Option<BatchRecord>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    async fn list_batches(&self, _limit: usize) -> Result<Vec<BatchRecord>, BridgeError> {
        Ok(vec![])
    }
    /// Return batches that still need boot/resume ownership: `Working` or `Canceling`.
    async fn active_batches(&self) -> Result<Vec<BatchRecord>, BridgeError> {
        Ok(vec![])
    }
    async fn batch_children(&self, _id: &BatchId) -> Result<Vec<TaskRecord>, BridgeError> {
        Ok(vec![])
    }
    /// Atomic insert-or-observe on `(batch_id, item_id)`. Spawn only on `Created`.
    async fn claim_batch_child(
        &self,
        _batch: &BatchId,
        _item: &str,
        _rec: &TaskRecord,
    ) -> Result<ChildClaim, BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    /// Atomically claim a batch child together with its initial attempt locator.
    async fn claim_batch_child_with_locator(
        &self,
        _batch: &BatchId,
        _item: &str,
        _rec: &TaskRecord,
        _locator: &TaskAttemptLocator,
    ) -> Result<ChildClaim, BridgeError> {
        // Fail before mutation unless child and locator admission is atomic.
        Err(BridgeError::StoreFailure)
    }
    /// CAS `Working` -> `Canceling`; false if not currently working.
    async fn cancel_batch_if_working(&self, _id: &BatchId, _ts: i64) -> Result<bool, BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    /// CAS `expect` -> `new`; false if the current status differs.
    async fn settle_batch_if_status(
        &self,
        _id: &BatchId,
        _expect: BatchStatus,
        _new: BatchStatus,
        _ts: i64,
    ) -> Result<bool, BridgeError> {
        Err(BridgeError::StoreFailure)
    }
    /// CAS `expect` -> `Failed`, recording the failure reason.
    async fn fail_batch_if_status(
        &self,
        _id: &BatchId,
        _expect: BatchStatus,
        _error: &str,
        _ts: i64,
    ) -> Result<bool, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    // ── Seq-bearing progress methods (Phase A: streaming reattach substrate) ──

    /// Record that a node has started executing. Returns the allocated seq.
    /// Re-starting the same node (resume re-emit) MUST NOT return an error —
    /// it upserts a fresh seq and ts, overwriting the previous start row.
    async fn record_node_started(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        ts: i64,
    ) -> Result<i64, BridgeError>;

    /// Record configuration intent with the start, atomically with its journal row.
    /// Journal-capable stores override this; legacy implementations retain start behavior.
    async fn record_node_started_with_selection(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        ts: i64,
        _selection: Option<&crate::domain::EffectiveConfig>,
    ) -> Result<i64, BridgeError> {
        self.record_node_started(task, node, operation_id, ts).await
    }

    /// Persist a node output checkpoint WITH a monotonic seq. Returns the seq.
    /// Removes the node's start row (the node is no longer "in progress").
    ///
    /// WRITE-ONCE per `(task,node)`, like `put_node_checkpoint` (W3b semantics):
    /// a node finishes once; on resume, already-finished nodes are seeded and do
    /// NOT re-checkpoint, so the durable (SQLite) impl uses a plain INSERT.
    #[allow(clippy::too_many_arguments)]
    async fn put_node_checkpoint_sequenced(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        output: &str,
        ok: bool,
        ts: i64,
        usage: Option<&crate::orch::UsageSnapshot>,
    ) -> Result<i64, BridgeError>;

    /// Compare-and-swap the complete candidate record atomically. None requires
    /// an absent row. Exact duplicate publication is idempotent; completion is
    /// write-once. Only Applied grants preparation permission; appending requires
    /// the current authoritative owner and verified preceding accounting evidence.
    /// Unsupported stores fail closed before preparation can escape.
    async fn put_candidate_progress_v1(
        &self,
        _task: &TaskId,
        _node: &NodeId,
        _expected: Option<&CandidateProgressV1>,
        _next: &CandidateProgressV1,
    ) -> Result<CandidatePublicationV1, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Publish a candidate completion and its matching sequenced node checkpoint
    /// in one transaction. Failure grants no successor or completion authority.
    #[allow(clippy::too_many_arguments)]
    async fn complete_candidate_v1(
        &self,
        _task: &TaskId,
        _node: &NodeId,
        _expected: &CandidateProgressV1,
        _next: &CandidateProgressV1,
        _operation: &OperationId,
        _ts: i64,
    ) -> Result<CandidatePublicationV1, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Candidate NodeCompletion publication, including canonical V2 checkpoint
    /// evidence and any selected policy trigger, atomically with progress/journal.
    /// Exact replay preserves the original sequence, timestamp and operation;
    /// changed output, usage, terminal or trigger refuses. None retains the legacy
    /// evidence-free contract and grants no structured recovery authority.
    #[allow(clippy::too_many_arguments)]
    async fn complete_candidate_v2(
        &self,
        _task: &TaskId,
        _node: &NodeId,
        _expected: &CandidateProgressV1,
        _next: &CandidateProgressV1,
        _operation: &OperationId,
        _ts: i64,
        _terminal_json: Option<&str>,
        _policy_trigger_json: Option<&str>,
    ) -> Result<CandidatePublicationV1, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Recovery read: bind visits to accounting and admitted attempt lineage.
    /// Completion must agree with the write-once node checkpoint, including usage.
    /// Either publication order interrupts while only one record is durable;
    /// conflicting records always interrupt. Absence grants no replay authority.
    async fn candidate_progress_v1(
        &self,
        _task: &TaskId,
        _node: &NodeId,
    ) -> Result<Option<CandidateProgressV1>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// V2 write-once checkpoint. Exact byte-for-byte replay is idempotent and
    /// returns the original sequence; any changed output, usage, terminal, or
    /// trigger is a conflict. When present, the trigger and its selected node
    /// terminal are committed atomically with the journal event.
    #[allow(clippy::too_many_arguments)]
    async fn put_node_checkpoint_sequenced_v2(
        &self,
        _task: &TaskId,
        _node: &NodeId,
        _operation_id: &OperationId,
        _output: &str,
        _ok: bool,
        _ts: i64,
        _usage: Option<&crate::orch::UsageSnapshot>,
        _terminal_json: &str,
        _policy_trigger_json: Option<&str>,
    ) -> Result<i64, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn node_terminal_evidence(
        &self,
        _task: &TaskId,
    ) -> Result<Vec<NodeTerminalEvidenceV1>, BridgeError> {
        Ok(Vec::new())
    }

    async fn reserve_node_terminal_rows_v3(
        &self,
        _task: &TaskId,
        _attempt: &AttemptId,
        _reservation: &crate::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn put_node_primary_sequenced_v3(
        &self,
        _task: &TaskId,
        _attempt: &AttemptId,
        _node: &NodeId,
        _operation_id: &OperationId,
        _ts: i64,
        _primary_json: &str,
    ) -> Result<i64, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn settle_node_cleanup_sequenced_v3(
        &self,
        _task: &TaskId,
        _attempt: &AttemptId,
        _node: &NodeId,
        _operation_id: &OperationId,
        _ts: i64,
        _cleanup_json: &str,
    ) -> Result<i64, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn node_terminal_evidence_v3(
        &self,
        _task: &TaskId,
        _attempt: &AttemptId,
    ) -> Result<Vec<NodeTerminalEvidenceV3>, BridgeError> {
        Ok(Vec::new())
    }

    async fn workflow_task_evidence(
        &self,
        _task: &TaskId,
    ) -> Result<WorkflowTaskEvidenceV1, BridgeError> {
        Ok(WorkflowTaskEvidenceV1::default())
    }

    /// Set the terminal status + result/error, recording a seq for the event.
    /// An Interrupted recovery refusal must atomically require Working status;
    /// a late refusal returns an error without changing the task or journal.
    /// Returns the seq.
    async fn set_terminal_sequenced(
        &self,
        task: &TaskId,
        operation_id: &OperationId,
        status: TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
    ) -> Result<i64, BridgeError>;

    /// Atomically write primary terminality together with immutable exact-attempt
    /// evidence and mark the public terminal projection pending. Implementations
    /// used for served workflows must override this method.
    #[allow(clippy::too_many_arguments)]
    async fn set_terminal_sequenced_pending(
        &self,
        _task: &TaskId,
        _operation_id: &OperationId,
        _status: TaskRecordStatus,
        _result: Option<&str>,
        _error: Option<&str>,
        _ts: i64,
        _attempt_id: &crate::ids::AttemptId,
        _terminal: &crate::workflow_history::AttemptTerminal,
    ) -> Result<i64, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    #[allow(clippy::too_many_arguments)]
    async fn compare_set_detached_terminal_v3(
        &self,
        _task: &TaskId,
        _attempt_id: &crate::ids::AttemptId,
        _operation_id: &OperationId,
        _status: TaskRecordStatus,
        _result: Option<&str>,
        _error: Option<&str>,
        _ts: i64,
        _terminal: &crate::workflow_history::AttemptTerminal,
    ) -> Result<DetachedTerminalCas, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Return one pending terminal projection, including its exact persisted
    /// terminal evidence. This is an internal recovery read and is intentionally
    /// not subject to the public Working projection.
    /// Unsupported recovery reads fail closed rather than fabricating an empty
    /// projection.
    async fn pending_terminal_projection(
        &self,
        _task: &TaskId,
    ) -> Result<Option<PendingTerminalProjection>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Return every terminal projection that must be reconciled before serving.
    /// Stores that do not implement the recovery scan fail closed at boot.
    async fn pending_terminal_projections(
        &self,
    ) -> Result<Vec<PendingTerminalProjection>, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Publish a pending terminal row only when the exact attempt still owns it.
    async fn mark_terminal_projection_ready(
        &self,
        _task: &TaskId,
        _attempt_id: &crate::ids::AttemptId,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    /// Persist a rich orchestration event with a monotonic seq.
    ///
    /// The default keeps custom test/wrapper stores source-compatible; durable
    /// stores that support the shared journal override it.
    async fn record_event_sequenced(
        &self,
        _task: &TaskId,
        _op: &OperationId,
        _ts: i64,
        _kind: crate::orch::OrchEventKind,
    ) -> Result<i64, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn journal_from(
        &self,
        task: &TaskId,
        after_seq: i64,
    ) -> Result<Vec<crate::orch::OrchEvent>, BridgeError>;

    async fn journal_fold_inputs(&self, task: &TaskId) -> Result<JournalFoldInputs, BridgeError> {
        let snap = self.progress_snapshot(task).await?;
        let events = self.journal_from(task, -1).await?;
        Ok(JournalFoldInputs {
            complete_from_birth: false,
            scalars: JournalScalars {
                status: snap.status,
                result: snap.result,
                error: snap.error,
                terminal_seq: snap.terminal_seq,
                cut_seq: snap.cut_seq,
            },
            events,
        })
    }

    /// Reconstruct the current progress state for streaming reattach.
    /// `checkpoints` is ordered by seq (ascending).
    ///
    /// Under the single-writer-per-task model (one detached runner writes; the
    /// handler reads) this returns a consistent point-in-time view; `cut_seq` is
    /// guaranteed >= every included seq.
    async fn progress_snapshot(&self, task: &TaskId) -> Result<TaskProgressSnapshot, BridgeError>;
}

#[derive(Clone)]
pub struct TaskStoreHarvestAuditStore {
    inner: Arc<dyn TaskStore>,
}

impl TaskStoreHarvestAuditStore {
    pub fn new(inner: Arc<dyn TaskStore>) -> Self {
        Self { inner }
    }
}

#[async_trait::async_trait]
impl HarvestAuditStore for TaskStoreHarvestAuditStore {
    async fn commit_bundle(
        &self,
        raw: HarvestRawRecordV1,
        decision: HarvestSanitizationDecisionV1,
    ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
        self.inner.commit_bundle(raw, decision).await
    }

    async fn get_by_audit_id(
        &self,
        audit_id: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        self.inner.get_by_audit_id(audit_id).await
    }

    async fn get_by_attempt_key(
        &self,
        run_id: &str,
        node_id: &str,
        attempt_id: u32,
        turn_id: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        self.inner
            .get_by_attempt_key(run_id, node_id, attempt_id, turn_id)
            .await
    }

    async fn list_by_task_id(
        &self,
        task_id: &str,
        after_audit_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        self.inner
            .list_by_task_id(task_id, after_audit_id, limit)
            .await
    }
}

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// Snapshot of a task's current progress for streaming reattach.
/// `checkpoints` is ordered by seq (ascending); tuple = `(node, output, ok, seq)`.
/// `starts` holds in-progress nodes that have started but not yet finished.
/// `terminal_seq` is the seq of the terminal event, if any.
/// `cut_seq` is the highest seq allocated so far (equals `terminal_seq` when terminal).
#[derive(Clone, Debug)]
pub struct TaskProgressSnapshot {
    pub status: TaskRecordStatus,
    pub result: Option<String>,
    pub error: Option<String>,
    pub checkpoints: Vec<(NodeId, String, bool, i64)>,
    /// `(node, start_seq)` — the seq when the node's start was recorded; the
    /// timestamp is intentionally not exposed.
    pub starts: Vec<(NodeId, i64)>,
    pub terminal_seq: Option<i64>,
    pub cut_seq: i64,
}

#[derive(Clone, Debug)]
pub struct JournalScalars {
    pub status: TaskRecordStatus,
    pub result: Option<String>,
    pub error: Option<String>,
    pub terminal_seq: Option<i64>,
    pub cut_seq: i64,
}

#[derive(Clone, Debug)]
pub struct JournalFoldInputs {
    pub complete_from_birth: bool,
    pub scalars: JournalScalars,
    pub events: Vec<crate::orch::OrchEvent>,
}

pub fn fold_journal_to_snapshot(
    events: &[crate::orch::OrchEvent],
    scalars: &JournalScalars,
) -> Result<TaskProgressSnapshot, BridgeError> {
    let mut checkpoints = Vec::new();
    let mut starts: Vec<(NodeId, i64)> = Vec::new();

    for event in events {
        match &event.kind {
            crate::orch::OrchEventKind::NodeStarted { node, .. } => {
                let node = NodeId::parse(node)?;
                starts.retain(|(started, _seq)| started != &node);
                starts.push((node, event.seq));
            }
            crate::orch::OrchEventKind::NodeFinished {
                node,
                ok,
                output,
                usage: _,
                ..
            } => {
                let node = NodeId::parse(node)?;
                starts.retain(|(started, _seq)| started != &node);
                checkpoints.push((node, output.clone(), *ok, event.seq));
            }
            crate::orch::OrchEventKind::Terminal { .. } => {
                starts.clear();
            }
            crate::orch::OrchEventKind::Progress { .. }
            | crate::orch::OrchEventKind::Usage { .. }
            | crate::orch::OrchEventKind::Plan { .. }
            | crate::orch::OrchEventKind::ToolCall { .. }
            | crate::orch::OrchEventKind::ToolCallUpdate { .. }
            | crate::orch::OrchEventKind::HarvestSanitizationDecision { .. } => {}
        }
    }

    // `cut_seq` is trusted verbatim from the tasks-row scalar (= `last_event_seq`), NOT clamped to
    // the max event seq. This relies on the load-bearing dual-store invariant: every sequenced
    // writer bumps `last_event_seq` THEN inserts its journal row at `seq == last_event_seq` in the
    // SAME transaction (SQLite) / under the SAME guard (Memory), so `cut_seq >= max journal seq`
    // always holds. A future writer that journals WITHOUT bumping `last_event_seq` would break this.
    Ok(TaskProgressSnapshot {
        status: scalars.status,
        result: scalars.result.clone(),
        error: scalars.error.clone(),
        checkpoints,
        starts,
        terminal_seq: scalars.terminal_seq,
        cut_seq: scalars.cut_seq,
    })
}

/// `(output, ok, ts, seq, usage)` stored per `(task_id, node_id)` checkpoint key.
type CheckpointValue = (String, bool, i64, i64, Option<crate::orch::UsageSnapshot>);

type HarvestAttemptKey = (String, String, u32, String);

#[derive(Default)]
struct HarvestMemoryState {
    by_audit_id: HashMap<String, HarvestAuditBundleV1>,
    by_attempt_key: HashMap<HarvestAttemptKey, String>,
}

fn harvest_attempt_key(raw: &HarvestRawRecordV1) -> HarvestAttemptKey {
    (
        raw.run_id.clone(),
        raw.node_id.clone(),
        raw.attempt_id,
        raw.turn_id.clone(),
    )
}

pub fn validate_harvest_bundle_shape(
    raw: &HarvestRawRecordV1,
    decision: &HarvestSanitizationDecisionV1,
) -> Result<(), HarvestAuditStoreError> {
    if raw.audit_id != decision.audit_id {
        return Err(HarvestAuditStoreError::Encoding(
            "raw and decision audit_id differ".to_string(),
        ));
    }
    if raw.schema_version != crate::harvest::HARVEST_SCHEMA_VERSION
        || decision.schema_version != crate::harvest::HARVEST_SCHEMA_VERSION
    {
        return Err(HarvestAuditStoreError::Encoding(
            "unsupported harvest audit schema version".to_string(),
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct MemoryNodeTerminalV3 {
    primary_json: String,
    cleanup_json: String,
    primary_seq: Option<i64>,
    cleanup_seq: Option<i64>,
    resource_flight_id: String,
}

/// In-memory `TaskStore` (the default when no DB path is configured). Production
/// use, not just a test fake — lives in `bridge-core` so `bridge-a2a-inbound`
/// can default to it WITHOUT depending on `bridge-store`.
pub struct MemoryTaskStore {
    now_ms: PersistenceClock,
    /// Coarse guard for Memory fold-input consistency across the split maps.
    /// Writers that touch both `inner` and `turn_log` must hold this before either map.
    recovery: RecoveryFence,
    journal_fold_guard: Mutex<()>,
    inner: Mutex<HashMap<String, TaskRecord>>,
    attempt_locators: Mutex<HashMap<String, TaskAttemptLocator>>,
    /// Global attempt admission index. The current locator remains keyed by task,
    /// while this index prevents a retired attempt identity from being reused.
    attempt_identities: Mutex<HashMap<String, (String, u32, String)>>,
    batches: Mutex<HashMap<BatchId, BatchRecord>>,
    /// Tasks created under S6 code have complete journal coverage from birth.
    birth: Mutex<HashSet<String>>,
    /// Key: (task_id, node_id) → (output, ok, ts, seq, usage)
    checkpoints: Mutex<HashMap<(String, String), CheckpointValue>>,
    /// Canonical R2f1a terminal bytes, keyed exactly like checkpoints.
    node_terminals: Mutex<HashMap<(String, String), String>>,
    /// Canonical R2f1a trigger bytes attached to the selected checkpoint.
    node_policy_triggers: Mutex<HashMap<(String, String), String>>,
    /// Inactive R2f1b rows keyed by (task, attempt, node).
    node_terminals_v3: Mutex<HashMap<(String, String, String), MemoryNodeTerminalV3>>,
    node_v3_reservations:
        Mutex<HashMap<(String, String), crate::workflow_history::AttemptReservationV3>>,
    atomic_v3_admissions: Mutex<HashMap<(String, String), AtomicV3AdmissionMarker>>,
    /// Additive task-level R2f1a outcome/trigger evidence.
    workflow_evidence: Mutex<HashMap<String, WorkflowTaskEvidenceV1>>,
    /// Per-task monotonic seq counter. Key: task_id.
    seq_counters: Mutex<HashMap<String, i64>>,
    /// Per-task terminal seq. Key: task_id.
    terminal_seqs: Mutex<HashMap<String, i64>>,
    /// In-progress node starts. Key: (task_id, node_id) → (seq, ts).
    /// Terminal rows withheld until summary/marker reconciliation succeeds.
    /// Key: task id.
    pending_terminal: Mutex<HashMap<String, PendingTerminalProjection>>,
    terminal_replay: Mutex<HashMap<String, PendingTerminalProjection>>,
    starts: Mutex<HashMap<(String, String), (i64, i64)>>,
    turn_log: Mutex<HashMap<String, TurnLogRow>>,
    /// Per-task durable orchestration journal rows. Key: task_id.
    journals: Mutex<HashMap<String, Vec<(i64, crate::orch::OrchEvent)>>>,
    harvest: Mutex<HarvestMemoryState>,
}

impl Default for MemoryTaskStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryTaskStore {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_wall_now_ms))
    }

    pub fn with_clock(now_ms: PersistenceClock) -> Self {
        Self {
            now_ms,
            recovery: RecoveryFence::default(),
            journal_fold_guard: Mutex::new(()),
            inner: Mutex::new(HashMap::new()),
            attempt_locators: Mutex::new(HashMap::new()),
            attempt_identities: Mutex::new(HashMap::new()),
            batches: Mutex::new(HashMap::new()),
            birth: Mutex::new(HashSet::new()),
            checkpoints: Mutex::new(HashMap::new()),
            node_terminals: Mutex::new(HashMap::new()),
            node_policy_triggers: Mutex::new(HashMap::new()),
            node_terminals_v3: Mutex::new(HashMap::new()),
            node_v3_reservations: Mutex::new(HashMap::new()),
            atomic_v3_admissions: Mutex::new(HashMap::new()),
            workflow_evidence: Mutex::new(HashMap::new()),
            seq_counters: Mutex::new(HashMap::new()),
            terminal_seqs: Mutex::new(HashMap::new()),
            starts: Mutex::new(HashMap::new()),
            pending_terminal: Mutex::new(HashMap::new()),
            terminal_replay: Mutex::new(HashMap::new()),
            turn_log: Mutex::new(HashMap::new()),
            journals: Mutex::new(HashMap::new()),
            harvest: Mutex::new(HarvestMemoryState::default()),
        }
    }

    fn validate_v3_root_admission(
        rec: &TaskRecord,
        locator: &TaskAttemptLocator,
        reservation: &crate::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        reservation
            .validate()
            .map_err(|_| BridgeError::StoreFailure)?;
        if rec.status != TaskRecordStatus::Working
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
        let mut flights = HashSet::with_capacity(reservation.nodes.len());
        for node in &reservation.nodes {
            if !flights.insert(node.resource_flight_id.as_str()) {
                return Err(BridgeError::StoreFailure);
            }
            crate::execution_policy::NodeCleanupRecordV2::pending(node.resource_flight_id.clone())
                .validate_for_attempt(&locator.identity.attempt_id, &node.resource_flight_id)
                .map_err(|_| BridgeError::StoreFailure)?;
        }
        Ok(())
    }

    fn retention_now_ms(&self) -> i64 {
        durable_retention_ms((self.now_ms)())
    }

    fn bump_last_artifact(row: &mut TaskRecord, artifact_ms: i64) {
        if row
            .last_artifact_ms
            .map(|existing| existing < artifact_ms)
            .unwrap_or(true)
        {
            row.last_artifact_ms = Some(artifact_ms);
        }
    }

    fn project_pending_as_working(&self, mut row: TaskRecord) -> TaskRecord {
        if self
            .pending_terminal
            .lock()
            .unwrap()
            .contains_key(row.id.as_str())
        {
            row.status = TaskRecordStatus::Working;
            row.result = None;
            row.error = None;
        }
        row
    }

    /// Allocate and return the next seq for the given task.
    /// Must be called with NO other locks held (takes seq_counters lock internally).
    fn next_seq(&self, task_id: &str) -> i64 {
        let mut g = self.seq_counters.lock().unwrap();
        let seq = g.entry(task_id.to_string()).or_insert(0);
        *seq += 1;
        *seq
    }
}

#[async_trait::async_trait]
impl HarvestAuditStore for MemoryTaskStore {
    async fn commit_bundle(
        &self,
        raw: HarvestRawRecordV1,
        decision: HarvestSanitizationDecisionV1,
    ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
        validate_harvest_bundle_shape(&raw, &decision)?;
        let key = harvest_attempt_key(&raw);
        let mut harvest = self.harvest.lock().unwrap();

        if let Some(existing_id) = harvest.by_attempt_key.get(&key) {
            if existing_id != &raw.audit_id {
                return Err(HarvestAuditStoreError::IntegrityConflict {
                    audit_id: raw.audit_id,
                });
            }
        }
        if let Some(existing) = harvest.by_audit_id.get(&raw.audit_id) {
            if existing.raw == raw && existing.decision == decision {
                return Ok(HarvestAuditCommit::AlreadyPresentIdentical);
            }
            return Err(HarvestAuditStoreError::IntegrityConflict {
                audit_id: raw.audit_id,
            });
        }

        let audit_id = raw.audit_id.clone();
        harvest.by_attempt_key.insert(key, audit_id.clone());
        harvest.by_audit_id.insert(
            audit_id,
            HarvestAuditBundleV1 {
                raw,
                decision,
                created_at_ms: self.retention_now_ms(),
            },
        );
        Ok(HarvestAuditCommit::Inserted)
    }

    async fn get_by_audit_id(
        &self,
        audit_id: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        Ok(self
            .harvest
            .lock()
            .unwrap()
            .by_audit_id
            .get(audit_id)
            .cloned())
    }

    async fn get_by_attempt_key(
        &self,
        run_id: &str,
        node_id: &str,
        attempt_id: u32,
        turn_id: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        let harvest = self.harvest.lock().unwrap();
        let key = (
            run_id.to_string(),
            node_id.to_string(),
            attempt_id,
            turn_id.to_string(),
        );
        Ok(harvest
            .by_attempt_key
            .get(&key)
            .and_then(|audit_id| harvest.by_audit_id.get(audit_id))
            .cloned())
    }

    async fn list_by_task_id(
        &self,
        task_id: &str,
        after_audit_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        let mut rows: Vec<_> = self
            .harvest
            .lock()
            .unwrap()
            .by_audit_id
            .values()
            .filter(|bundle| bundle.raw.task_id == task_id)
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.raw.audit_id.cmp(&b.raw.audit_id))
        });
        if let Some(after) = after_audit_id {
            if let Some(pos) = rows.iter().position(|bundle| bundle.raw.audit_id == after) {
                rows = rows.split_off(pos + 1);
            } else {
                rows.clear();
            }
        }
        rows.truncate(limit as usize);
        Ok(rows)
    }
}

impl MemoryTaskStore {
    #[allow(clippy::too_many_arguments)]
    fn claim_resume_attempt_with_locator_inner(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
        expected: &TaskAttemptLocator,
        next: &TaskAttemptLocator,
        generation: Option<u32>,
    ) -> Result<ResumeClaim, BridgeError> {
        if !expected.belongs_to(task) || !next.is_direct_successor_of(expected) {
            return Err(BridgeError::StoreFailure);
        }
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut tasks = self.inner.lock().unwrap();
        let mut locators = self.attempt_locators.lock().unwrap();
        let mut identities = self.attempt_identities.lock().unwrap();
        let row = tasks
            .get_mut(task.as_str())
            .ok_or(BridgeError::StoreFailure)?;
        if generation.is_some() && self.recovery.claimed(task) {
            return Err(BridgeError::StoreFailure);
        }
        if row.status != TaskRecordStatus::Working
            || generation.is_some_and(|n| n != row.resume_attempts)
            || locators.get(task.as_str()) != Some(expected)
        {
            return Err(BridgeError::StoreFailure);
        }
        if row.resume_attempts >= cap {
            return Ok(ResumeClaim::Exhausted);
        }
        if identities.contains_key(next.identity.attempt_id.as_str())
            || identities.values().any(|(execution, ordinal, _)| {
                execution == next.identity.execution_id.as_str()
                    && *ordinal == next.identity.ordinal
            })
        {
            return Err(BridgeError::StoreFailure);
        }
        row.resume_attempts = row
            .resume_attempts
            .checked_add(1)
            .ok_or(BridgeError::StoreFailure)?;
        row.updated_ms = durable_retention_ms(now_ms);
        locators.insert(task.as_str().to_string(), next.clone());
        identities.insert(
            next.identity.attempt_id.as_str().to_owned(),
            (
                next.identity.execution_id.as_str().to_owned(),
                next.identity.ordinal,
                task.as_str().to_owned(),
            ),
        );
        if generation.is_some() {
            self.recovery.mark_claimed(task, &next.identity.attempt_id);
        }
        Ok(ResumeClaim::Resumable {
            attempt: row.resume_attempts,
        })
    }
    #[allow(clippy::too_many_arguments)]
    fn set_terminal_sequenced_inner(
        &self,
        task: &TaskId,
        operation_id: &OperationId,
        status: TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        generation: Option<u32>,
    ) -> Result<i64, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let workflow_outcome = match status {
            TaskRecordStatus::Completed => {
                crate::execution_policy::WorkflowDurableOutcomeV1::Completed
            }
            TaskRecordStatus::Failed => crate::execution_policy::WorkflowDurableOutcomeV1::Failed,
            TaskRecordStatus::Canceled => {
                crate::execution_policy::WorkflowDurableOutcomeV1::Canceled
            }
            TaskRecordStatus::Interrupted => {
                crate::execution_policy::WorkflowDurableOutcomeV1::Interrupted
            }
            TaskRecordStatus::Working => return Err(BridgeError::StoreFailure),
        };
        if self
            .pending_terminal
            .lock()
            .unwrap()
            .contains_key(task.as_str())
        {
            return Err(BridgeError::StoreFailure);
        }
        let artifact_ms = self.retention_now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            if generation.is_some_and(|n| n != row.resume_attempts || self.recovery.claimed(task))
                || (generation.is_some() || status == TaskRecordStatus::Interrupted)
                    && row.status != TaskRecordStatus::Working
            {
                return Err(BridgeError::StoreFailure);
            }
            Self::bump_last_artifact(row, artifact_ms);
        }
        let seq = self.next_seq(task.as_str());
        {
            let mut g = self.inner.lock().unwrap();
            let row = g.get_mut(task.as_str()).ok_or(BridgeError::StoreFailure)?;
            row.status = status;
            row.result = result.map(|s| s.to_string());
            row.error = error.map(|s| s.to_string());
            row.updated_ms = durable_retention_ms(ts);
        }
        // Record the terminal seq.
        {
            let mut tg = self.terminal_seqs.lock().unwrap();
            tg.insert(task.as_str().to_string(), seq);
        }
        // Clear all start rows for this task.
        {
            let mut sg = self.starts.lock().unwrap();
            sg.retain(|(tid, _nid), _| tid != task.as_str());
        }
        let event = crate::orch::OrchEvent {
            v: crate::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: crate::orch::OrchEventKind::Terminal {
                status: terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_string(),
            },
        };
        self.journals
            .lock()
            .unwrap()
            .entry(task.as_str().to_string())
            .or_default()
            .push((seq, event));
        self.workflow_evidence
            .lock()
            .unwrap()
            .entry(task.as_str().to_owned())
            .or_default()
            .workflow_outcome = Some(workflow_outcome);
        Ok(seq)
    }
}

#[async_trait::async_trait]
impl TaskStore for MemoryTaskStore {
    fn recovery_fence(&self) -> Option<&RecoveryFence> {
        Some(&self.recovery)
    }

    async fn create(&self, rec: &TaskRecord) -> Result<(), BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        if g.contains_key(rec.id.as_str()) {
            return Err(BridgeError::StoreFailure);
        }
        g.insert(rec.id.as_str().to_string(), rec.clone());
        self.birth
            .lock()
            .unwrap()
            .insert(rec.id.as_str().to_string());
        Ok(())
    }
    async fn create_with_attempt_locator(
        &self,
        rec: &TaskRecord,
        locator: &TaskAttemptLocator,
    ) -> Result<(), BridgeError> {
        if !locator.belongs_to(&rec.id) {
            return Err(BridgeError::StoreFailure);
        }
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut tasks = self.inner.lock().unwrap();
        let mut locators = self.attempt_locators.lock().unwrap();
        let mut identities = self.attempt_identities.lock().unwrap();
        if tasks.contains_key(rec.id.as_str())
            || locators.contains_key(rec.id.as_str())
            || identities.contains_key(locator.identity.attempt_id.as_str())
            || identities.values().any(|(execution, ordinal, _)| {
                execution == locator.identity.execution_id.as_str()
                    && *ordinal == locator.identity.ordinal
            })
        {
            return Err(BridgeError::StoreFailure);
        }
        tasks.insert(rec.id.as_str().to_owned(), rec.clone());
        locators.insert(rec.id.as_str().to_owned(), locator.clone());
        identities.insert(
            locator.identity.attempt_id.as_str().to_owned(),
            (
                locator.identity.execution_id.as_str().to_owned(),
                locator.identity.ordinal,
                rec.id.as_str().to_owned(),
            ),
        );
        self.birth
            .lock()
            .unwrap()
            .insert(rec.id.as_str().to_owned());
        Ok(())
    }

    async fn create_with_attempt_locator_and_v3_reservation(
        &self,
        rec: &TaskRecord,
        locator: &TaskAttemptLocator,
        reservation: &crate::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        Self::validate_v3_root_admission(rec, locator, reservation)?;
        let marker = validate_atomic_v3_admission_marker(rec, locator, reservation)?;
        let cleanup_rows = reservation
            .nodes
            .iter()
            .map(|node| {
                let cleanup = crate::execution_policy::NodeCleanupRecordV2::pending(
                    node.resource_flight_id.clone(),
                );
                let cleanup_json = String::from_utf8(
                    cleanup
                        .encode_canonical()
                        .map_err(|_| BridgeError::StoreFailure)?,
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                Ok::<_, BridgeError>((node.node.as_str().to_owned(), cleanup_json))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut tasks = self.inner.lock().unwrap();
        let mut locators = self.attempt_locators.lock().unwrap();
        let mut identities = self.attempt_identities.lock().unwrap();
        let mut reservations = self.node_v3_reservations.lock().unwrap();
        let mut markers = self.atomic_v3_admissions.lock().unwrap();
        let mut rows = self.node_terminals_v3.lock().unwrap();
        let reservation_key = (
            rec.id.as_str().to_owned(),
            locator.identity.attempt_id.as_str().to_owned(),
        );
        if tasks.contains_key(rec.id.as_str())
            || locators.contains_key(rec.id.as_str())
            || identities.contains_key(locator.identity.attempt_id.as_str())
            || identities.values().any(|(execution, ordinal, _)| {
                execution == locator.identity.execution_id.as_str()
                    && *ordinal == locator.identity.ordinal
            })
            || reservations.contains_key(&reservation_key)
            || markers.contains_key(&reservation_key)
            || reservation.nodes.iter().any(|node| {
                rows.values()
                    .any(|row| row.resource_flight_id == node.resource_flight_id.as_str())
            })
            || rows.keys().any(|(task, attempt, _)| {
                task == rec.id.as_str() && attempt == locator.identity.attempt_id.as_str()
            })
        {
            return Err(BridgeError::StoreFailure);
        }
        tasks.insert(rec.id.as_str().to_owned(), rec.clone());
        locators.insert(rec.id.as_str().to_owned(), locator.clone());
        identities.insert(
            locator.identity.attempt_id.as_str().to_owned(),
            (
                locator.identity.execution_id.as_str().to_owned(),
                locator.identity.ordinal,
                rec.id.as_str().to_owned(),
            ),
        );
        markers.insert(reservation_key.clone(), marker);
        let placeholder = crate::workflow_history::node_primary_placeholder_v3();
        for (node_id, cleanup_json) in cleanup_rows {
            let resource_flight_id = reservation
                .node(&NodeId::parse(&node_id).map_err(|_| BridgeError::StoreFailure)?)
                .ok_or(BridgeError::StoreFailure)?
                .resource_flight_id
                .as_str()
                .to_owned();
            rows.insert(
                (
                    rec.id.as_str().to_owned(),
                    locator.identity.attempt_id.as_str().to_owned(),
                    node_id,
                ),
                MemoryNodeTerminalV3 {
                    primary_json: placeholder.clone(),
                    cleanup_json,
                    primary_seq: None,
                    cleanup_seq: None,
                    resource_flight_id,
                },
            );
        }
        reservations.insert(reservation_key, reservation.clone());
        self.birth
            .lock()
            .unwrap()
            .insert(rec.id.as_str().to_owned());
        Ok(())
    }
    async fn set_terminal(
        &self,
        id: &TaskId,
        status: TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        updated_ms: i64,
    ) -> Result<(), BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        if self
            .pending_terminal
            .lock()
            .unwrap()
            .contains_key(id.as_str())
        {
            return Err(BridgeError::StoreFailure);
        }
        let mut g = self.inner.lock().unwrap();
        let row = g.get_mut(id.as_str()).ok_or(BridgeError::StoreFailure)?;
        row.status = status;
        row.result = result.map(|s| s.to_string());
        row.error = error.map(|s| s.to_string());
        row.updated_ms = durable_retention_ms(updated_ms);
        Ok(())
    }
    async fn put_attempt_locator(
        &self,
        task: &TaskId,
        locator: &TaskAttemptLocator,
    ) -> Result<(), BridgeError> {
        if !locator.belongs_to(task) {
            return Err(BridgeError::StoreFailure);
        }
        let _guard = self.journal_fold_guard.lock().unwrap();
        if !self.inner.lock().unwrap().contains_key(task.as_str()) {
            return Err(BridgeError::TaskNotFound);
        }
        let mut locators = self.attempt_locators.lock().unwrap();
        let mut identities = self.attempt_identities.lock().unwrap();
        if locators.contains_key(task.as_str())
            || identities.contains_key(locator.identity.attempt_id.as_str())
            || identities.values().any(|(execution, ordinal, _)| {
                execution == locator.identity.execution_id.as_str()
                    && *ordinal == locator.identity.ordinal
            })
        {
            return Err(BridgeError::StoreFailure);
        }
        locators.insert(task.as_str().to_string(), locator.clone());
        identities.insert(
            locator.identity.attempt_id.as_str().to_owned(),
            (
                locator.identity.execution_id.as_str().to_owned(),
                locator.identity.ordinal,
                task.as_str().to_owned(),
            ),
        );
        Ok(())
    }

    async fn mark_attempt_telemetry_unavailable(
        &self,
        task: &TaskId,
        attempt: &crate::ids::AttemptId,
        reason: crate::workflow_history::LedgerUnavailableReason,
    ) -> Result<(), BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut locators = self.attempt_locators.lock().unwrap();
        let locator = locators
            .get_mut(task.as_str())
            .ok_or(BridgeError::StoreFailure)?;
        if &locator.identity.attempt_id != attempt {
            return Err(BridgeError::StoreFailure);
        }
        locator.telemetry_unavailable = Some(reason);
        Ok(())
    }

    async fn get_attempt_locator(
        &self,
        task: &TaskId,
    ) -> Result<Option<TaskAttemptLocator>, BridgeError> {
        Ok(self
            .attempt_locators
            .lock()
            .unwrap()
            .get(task.as_str())
            .cloned())
    }

    async fn terminal_attempts_with_telemetry_markers(
        &self,
    ) -> Result<Vec<crate::ids::AttemptId>, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let pending = self.pending_terminal.lock().unwrap();
        let tasks = self.inner.lock().unwrap();
        let locators = self.attempt_locators.lock().unwrap();
        let mut attempts = Vec::new();
        for (task_id, task) in tasks.iter() {
            if !task.status.is_terminal() || pending.contains_key(task_id) {
                continue;
            }
            let Some(locator) = locators.get(task_id) else {
                continue;
            };
            if !locator.belongs_to(&task.id) {
                return Err(BridgeError::StoreFailure);
            }
            if locator.telemetry_unavailable.is_some() {
                attempts.push(locator.identity.attempt_id.clone());
            }
        }
        attempts.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(attempts)
    }

    async fn get(&self, id: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let row = self.inner.lock().unwrap().get(id.as_str()).cloned();
        Ok(row.map(|row| self.project_pending_as_working(row)))
    }
    async fn list(&self, limit: usize) -> Result<Vec<TaskRecord>, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let pending = self.pending_terminal.lock().unwrap();
        let g = self.inner.lock().unwrap();
        let mut v: Vec<TaskRecord> = g
            .values()
            .cloned()
            .map(|mut row| {
                if pending.contains_key(row.id.as_str()) {
                    row.status = TaskRecordStatus::Working;
                    row.result = None;
                    row.error = None;
                }
                row
            })
            .collect();
        v.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
        v.truncate(limit);
        Ok(v)
    }
    async fn sweep_interrupted(&self, updated_ms: i64) -> Result<u64, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        let mut n = 0;
        for row in g.values_mut() {
            if row.status == TaskRecordStatus::Working {
                row.status = TaskRecordStatus::Interrupted;
                row.error = Some("interrupted (serve restarted)".into());
                row.updated_ms = durable_retention_ms(updated_ms);
                n += 1;
            }
        }
        Ok(n)
    }
    async fn cancel_if_working(&self, id: &TaskId, updated_ms: i64) -> Result<bool, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        match g.get_mut(id.as_str()) {
            Some(row) if row.status == TaskRecordStatus::Working => {
                row.status = TaskRecordStatus::Canceled;
                row.updated_ms = durable_retention_ms(updated_ms);
                Ok(true)
            }
            _ => Ok(false), // missing or already terminal — do not clobber
        }
    }
    async fn put_node_checkpoint(
        &self,
        task: &TaskId,
        node: &NodeId,
        output: &str,
        ok: bool,
        ts: i64,
    ) -> Result<(), BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let key = (task.as_str().to_string(), node.as_str().to_string());
        let mut g = self.checkpoints.lock().unwrap();
        if g.contains_key(&key) {
            return Err(BridgeError::StoreFailure);
        }
        let artifact_ms = self.retention_now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            Self::bump_last_artifact(row, artifact_ms);
        }
        g.insert(key, (output.to_string(), ok, ts, 0, None));
        Ok(())
    }
    async fn node_checkpoints(
        &self,
        task: &TaskId,
    ) -> Result<Vec<(NodeId, String, bool, Option<crate::orch::UsageSnapshot>)>, BridgeError> {
        let g = self.checkpoints.lock().unwrap();
        let mut out = Vec::new();
        for ((tid, nid), (output, ok, _ts, _seq, usage)) in g.iter() {
            if tid == task.as_str() {
                let node = NodeId::parse(nid).map_err(|_| BridgeError::StoreFailure)?;
                out.push((node, output.clone(), *ok, usage.clone()));
            }
        }
        Ok(out)
    }
    async fn claim_resume_attempt(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
    ) -> Result<ResumeClaim, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        let row = g.get_mut(task.as_str()).ok_or(BridgeError::StoreFailure)?;
        if row.resume_attempts >= cap {
            return Ok(ResumeClaim::Exhausted);
        }
        row.resume_attempts += 1;
        row.updated_ms = durable_retention_ms(now_ms); // last_resume_ms is folded into updated_ms for the in-memory store; the SQLite store has the dedicated column.
        Ok(ResumeClaim::Resumable {
            attempt: row.resume_attempts,
        })
    }
    async fn claim_resume_attempt_with_locator(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
        expected: &TaskAttemptLocator,
        next: &TaskAttemptLocator,
    ) -> Result<ResumeClaim, BridgeError> {
        self.claim_resume_attempt_with_locator_inner(task, cap, now_ms, expected, next, None)
    }
    async fn claim_recovery_attempt(
        &self,
        observed: &TaskRecord,
        cap: u32,
        now_ms: i64,
        expected: &TaskAttemptLocator,
        next: &TaskAttemptLocator,
    ) -> Result<ResumeClaim, BridgeError> {
        if observed.status != TaskRecordStatus::Working {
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
    async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
        let g = self.inner.lock().unwrap();
        Ok(g.values()
            .filter(|r| r.status == TaskRecordStatus::Working)
            .cloned()
            .collect())
    }

    async fn upsert_turn_finished(&self, row: &TurnLogFinished) -> Result<(), BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let artifact_ms = self.retention_now_ms();
        if let Some(task) = row.ctx.task_id.as_ref() {
            let mut inner = self.inner.lock().unwrap();
            if let Some(task_row) = inner.get_mut(task.as_str()) {
                Self::bump_last_artifact(task_row, artifact_ms);
            }
        }
        let mut g = self.turn_log.lock().unwrap();
        let entry = g
            .entry(row.ctx.turn_id.as_str().to_string())
            .or_insert_with(|| TurnLogRow {
                turn_id: row.ctx.turn_id.clone(),
                session_id: row.ctx.session_id.clone(),
                task_id: row.ctx.task_id.clone(),
                workflow: row.ctx.workflow.clone(),
                node: row.ctx.node.clone(),
                attempt: row.ctx.attempt,
                agent: row.ctx.agent.clone(),
                model: row.ctx.model.clone(),
                effort: row.ctx.effort.clone(),
                mode: row.ctx.mode.clone(),
                prompt_id: row.ctx.prompt_id.clone(),
                started_ms: None,
                completed_ms: None,
                latency_ms: None,
                ttft_ms: None,
                outcome: None,
                failure_class: None,
                total_tokens: None,
                input_tokens: None,
                output_tokens: None,
                thought_tokens: None,
                cached_read_tokens: None,
                cached_write_tokens: None,
                cost_amount: None,
                cost_currency: None,
                traceparent: row.ctx.traceparent.clone(),
                usage_finalized_ms: None,
                usage_finalization_kind: "pending".to_string(),
            });
        entry.session_id = row.ctx.session_id.clone();
        entry.task_id = row.ctx.task_id.clone();
        entry.workflow = row.ctx.workflow.clone();
        entry.node = row.ctx.node.clone();
        entry.attempt = row.ctx.attempt;
        entry.agent = row.ctx.agent.clone();
        entry.model = row.ctx.model.clone();
        entry.effort = row.ctx.effort.clone();
        entry.mode = row.ctx.mode.clone();
        entry.prompt_id = row.ctx.prompt_id.clone();
        entry.traceparent = row.ctx.traceparent.clone();
        entry.started_ms = Some(row.started_ms);
        entry.completed_ms = Some(row.completed_ms);
        entry.latency_ms = Some(row.latency.as_millis() as u64);
        entry.ttft_ms = row.ttft.map(|d| d.as_millis() as u64);
        let (outcome, failure_class) = turn_log_outcome_strings(&row.outcome);
        entry.outcome = Some(outcome.to_string());
        entry.failure_class = failure_class.map(str::to_string);
        Ok(())
    }

    async fn finalize_turn_usage(&self, row: &TurnLogFinalized) -> Result<(), BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let persistence_ms = self.retention_now_ms();
        let mut g = self.turn_log.lock().unwrap();
        let entry = g
            .get_mut(row.ctx.turn_id.as_str())
            .ok_or(BridgeError::StoreFailure)?;
        if entry.completed_ms.is_none() {
            return Err(BridgeError::StoreFailure);
        }
        if entry.usage_finalized_ms.is_some() {
            let expected = match &row.finalization {
                TurnUsageFinalization::Usage(_) => "usage",
                TurnUsageFinalization::NoUsage => "no_usage",
            };
            return if entry.usage_finalization_kind == expected {
                Ok(())
            } else {
                Err(BridgeError::StoreFailure)
            };
        }
        match &row.finalization {
            TurnUsageFinalization::Usage(usage) => {
                if let Some(term) = usage.terminal.as_ref() {
                    entry.total_tokens = Some(term.total_tokens);
                    entry.input_tokens = term.input_tokens;
                    entry.output_tokens = term.output_tokens;
                    entry.thought_tokens = term.thought_tokens;
                    entry.cached_read_tokens = term.cached_read_tokens;
                    entry.cached_write_tokens = term.cached_write_tokens;
                }
                if let Some(cost) = usage.cost.as_ref() {
                    entry.cost_amount = Some(cost.amount);
                    entry.cost_currency = Some(cost.currency.clone());
                }
                entry.usage_finalization_kind = "usage".to_string();
            }
            TurnUsageFinalization::NoUsage => {
                let has_usage = entry.total_tokens.is_some()
                    || entry.input_tokens.is_some()
                    || entry.output_tokens.is_some()
                    || entry.thought_tokens.is_some()
                    || entry.cached_read_tokens.is_some()
                    || entry.cached_write_tokens.is_some()
                    || entry.cost_amount.is_some()
                    || entry.cost_currency.is_some();
                if has_usage {
                    return Err(BridgeError::StoreFailure);
                }
                entry.usage_finalization_kind = "no_usage".to_string();
            }
        }
        entry.usage_finalized_ms = Some(persistence_ms);
        if let Some(task) = entry.task_id.as_ref() {
            let mut inner = self.inner.lock().unwrap();
            if let Some(task_row) = inner.get_mut(task.as_str()) {
                Self::bump_last_artifact(task_row, persistence_ms);
            }
        }
        Ok(())
    }

    async fn turn_log_rows(&self) -> Result<Vec<TurnLogRow>, BridgeError> {
        let mut rows: Vec<_> = self.turn_log.lock().unwrap().values().cloned().collect();
        rows.sort_by(|a, b| a.turn_id.as_str().cmp(b.turn_id.as_str()));
        Ok(rows)
    }

    async fn turn_log_row(&self, turn_id: &TurnId) -> Result<Option<TurnLogRow>, BridgeError> {
        Ok(self.turn_log.lock().unwrap().get(turn_id.as_str()).cloned())
    }

    async fn turn_log_rows_for_task(
        &self,
        task: &TaskId,
        limit: usize,
    ) -> Result<Vec<TurnLogRow>, BridgeError> {
        let mut rows: Vec<_> = self
            .turn_log
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.task_id.as_ref().map(|t| t.as_str()) == Some(task.as_str()))
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.completed_ms
                .unwrap_or(i64::MAX)
                .cmp(&b.completed_ms.unwrap_or(i64::MAX))
                .then_with(|| a.turn_id.as_str().cmp(b.turn_id.as_str()))
        });
        rows.truncate(limit);
        Ok(rows)
    }

    async fn turn_log_usage_for_task(
        &self,
        task: &TaskId,
    ) -> Result<Option<TaskUsageAgg>, BridgeError> {
        let rows: Vec<_> = self
            .turn_log
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.task_id.as_ref().map(|t| t.as_str()) == Some(task.as_str()))
            .cloned()
            .collect();

        if rows.is_empty() {
            return Ok(None);
        }

        let mut total_tokens = None::<u64>;
        let mut input_tokens = None::<u64>;
        let mut output_tokens = None::<u64>;
        let all_input_present = rows.iter().all(|row| row.input_tokens.is_some());
        let all_output_present = rows.iter().all(|row| row.output_tokens.is_some());
        let mut thought_tokens = None::<u64>;
        let mut cached_read_tokens = None::<u64>;
        let mut cached_write_tokens = None::<u64>;
        let mut cost_amount = None::<f64>;
        let mut currencies = std::collections::HashSet::new();
        let mut at_ms = 0_i64;

        for row in &rows {
            let row_total = row.total_tokens.or_else(|| {
                if row.input_tokens.is_some() || row.output_tokens.is_some() {
                    Some(row.input_tokens.unwrap_or(0) + row.output_tokens.unwrap_or(0))
                } else {
                    None
                }
            });
            if let Some(v) = row_total {
                total_tokens = Some(total_tokens.unwrap_or(0) + v);
            }
            if all_input_present {
                if let Some(v) = row.input_tokens {
                    input_tokens = Some(input_tokens.unwrap_or(0) + v);
                }
            }
            if all_output_present {
                if let Some(v) = row.output_tokens {
                    output_tokens = Some(output_tokens.unwrap_or(0) + v);
                }
            }
            if let Some(v) = row.thought_tokens {
                thought_tokens = Some(thought_tokens.unwrap_or(0) + v);
            }
            if let Some(v) = row.cached_read_tokens {
                cached_read_tokens = Some(cached_read_tokens.unwrap_or(0) + v);
            }
            if let Some(v) = row.cached_write_tokens {
                cached_write_tokens = Some(cached_write_tokens.unwrap_or(0) + v);
            }
            if let (Some(amount), Some(currency)) = (row.cost_amount, row.cost_currency.as_ref()) {
                cost_amount = Some(cost_amount.unwrap_or(0.0) + amount);
                currencies.insert(currency.clone());
            }
            if let Some(ms) = row.completed_ms {
                at_ms = at_ms.max(ms);
            }
        }

        let cost = if currencies.len() == 1 {
            cost_amount.map(|amount| crate::orch::UsageCost {
                amount,
                currency: currencies.into_iter().next().unwrap(),
            })
        } else {
            None
        };

        Ok(Some(TaskUsageAgg {
            rows: rows.len() as u64,
            total_tokens,
            input_tokens,
            output_tokens,
            thought_tokens,
            cached_read_tokens,
            cached_write_tokens,
            cost,
            at_ms,
        }))
    }

    async fn latest_turn_log_row_for_session(
        &self,
        session: &ContextId,
    ) -> Result<Option<TurnLogRow>, BridgeError> {
        let rows = self.turn_log.lock().unwrap();
        Ok(rows
            .values()
            .filter(|row| row.session_id.as_str() == session.as_str())
            .max_by(|a, b| {
                a.completed_ms
                    .unwrap_or(i64::MIN)
                    .cmp(&b.completed_ms.unwrap_or(i64::MIN))
                    .then_with(|| a.turn_id.as_str().cmp(b.turn_id.as_str()))
            })
            .cloned())
    }

    async fn journal_jsonl_bounded(
        &self,
        task: &TaskId,
        max_events: usize,
        max_bytes: usize,
    ) -> Result<JournalRead, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut events = self
            .journals
            .lock()
            .unwrap()
            .get(task.as_str())
            .cloned()
            .unwrap_or_default();
        let pending_seq = self
            .pending_terminal
            .lock()
            .unwrap()
            .get(task.as_str())
            .map(|pending| pending.terminal_seq);
        events.retain(|(seq, _)| pending_seq.is_none_or(|terminal| *seq < terminal));

        // Preflight (mirrors the SQLite COUNT/SUM): compute the event count and total
        // JSONL byte size WITHOUT retaining the assembled body, so an over-limit journal
        // is rejected as `TooLarge` before we ever build the response string.
        let events_count = events.len() as u64;
        let mut bytes = 0_u64;
        for (_seq, event) in &events {
            let line = serde_json::to_string(event).map_err(|_| BridgeError::StoreFailure)?;
            bytes += line.len() as u64 + 1;
        }

        if events.len() > max_events || bytes as usize > max_bytes {
            return Ok(JournalRead::TooLarge {
                events: events_count,
                bytes,
            });
        }

        // Under both caps: assemble the bounded body (≤ max_bytes).
        let mut jsonl = String::with_capacity(bytes as usize);
        for (_seq, event) in &events {
            let line = serde_json::to_string(event).map_err(|_| BridgeError::StoreFailure)?;
            jsonl.push_str(&line);
            jsonl.push('\n');
        }
        Ok(JournalRead::Body {
            jsonl,
            events: events_count,
            bytes,
        })
    }

    async fn node_checkpoint_nodes(&self, task: &TaskId) -> Result<Vec<NodeId>, BridgeError> {
        let g = self.checkpoints.lock().unwrap();
        let mut rows = Vec::new();
        for ((tid, nid), (_output, _ok, ts, seq, _usage)) in g.iter() {
            if tid == task.as_str() {
                rows.push((
                    *seq,
                    *ts,
                    NodeId::parse(nid).map_err(|_| BridgeError::StoreFailure)?,
                ));
            }
        }
        rows.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.as_str().cmp(b.2.as_str()))
        });
        Ok(rows.into_iter().map(|(_seq, _ts, node)| node).collect())
    }

    async fn node_checkpoint_output(
        &self,
        task: &TaskId,
        node: &NodeId,
        max_bytes: usize,
    ) -> Result<Option<NodeCheckpointOutput>, BridgeError> {
        let g = self.checkpoints.lock().unwrap();
        let Some((output, ok, _ts, _seq, usage)) =
            g.get(&(task.as_str().to_string(), node.as_str().to_string()))
        else {
            return Ok(None);
        };
        let bytes = output.len() as u64;
        if bytes as usize > max_bytes {
            return Ok(Some(NodeCheckpointOutput::TooLarge { bytes }));
        }
        Ok(Some(NodeCheckpointOutput::Found {
            output: output.clone(),
            ok: *ok,
            usage: usage.clone(),
            bytes,
        }))
    }

    async fn create_batch(&self, rec: &BatchRecord) -> Result<(), BridgeError> {
        let mut g = self.batches.lock().unwrap();
        if g.contains_key(&rec.id) {
            return Err(BridgeError::StoreFailure);
        }
        g.insert(rec.id.clone(), rec.clone());
        Ok(())
    }

    async fn get_batch(&self, id: &BatchId) -> Result<Option<BatchRecord>, BridgeError> {
        Ok(self.batches.lock().unwrap().get(id).cloned())
    }

    async fn list_batches(&self, limit: usize) -> Result<Vec<BatchRecord>, BridgeError> {
        let g = self.batches.lock().unwrap();
        let mut v: Vec<BatchRecord> = g.values().cloned().collect();
        v.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
        v.truncate(limit);
        Ok(v)
    }

    async fn active_batches(&self) -> Result<Vec<BatchRecord>, BridgeError> {
        let g = self.batches.lock().unwrap();
        Ok(g.values()
            .filter(|r| matches!(r.status, BatchStatus::Working | BatchStatus::Canceling))
            .cloned()
            .collect())
    }

    async fn batch_children(&self, id: &BatchId) -> Result<Vec<TaskRecord>, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let pending = self.pending_terminal.lock().unwrap();
        let g = self.inner.lock().unwrap();
        Ok(g.values()
            .filter(|r| r.batch_id.as_ref() == Some(id))
            .cloned()
            .map(|mut row| {
                if pending.contains_key(row.id.as_str()) {
                    row.status = TaskRecordStatus::Working;
                    row.result = None;
                    row.error = None;
                }
                row
            })
            .collect())
    }

    async fn claim_batch_child(
        &self,
        batch: &BatchId,
        item: &str,
        rec: &TaskRecord,
    ) -> Result<ChildClaim, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        if let Some(existing) = g
            .values()
            .find(|r| r.batch_id.as_ref() == Some(batch) && r.item_id.as_deref() == Some(item))
        {
            return Ok(if existing.status == TaskRecordStatus::Working {
                ChildClaim::ExistingWorking
            } else {
                ChildClaim::ExistingTerminal
            });
        }
        if g.contains_key(rec.id.as_str()) {
            return Err(BridgeError::StoreFailure);
        }
        let mut rec = rec.clone();
        rec.batch_id = Some(batch.clone());
        rec.item_id = Some(item.to_string());
        let task_id = rec.id.as_str().to_string();
        g.insert(task_id.clone(), rec);
        self.birth.lock().unwrap().insert(task_id);
        Ok(ChildClaim::Created)
    }

    async fn claim_batch_child_with_locator(
        &self,
        batch: &BatchId,
        item: &str,
        rec: &TaskRecord,
        locator: &TaskAttemptLocator,
    ) -> Result<ChildClaim, BridgeError> {
        if !locator.belongs_to(&rec.id) {
            return Err(BridgeError::StoreFailure);
        }
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut tasks = self.inner.lock().unwrap();
        if let Some(existing) = tasks.values().find(|row| {
            row.batch_id.as_ref() == Some(batch) && row.item_id.as_deref() == Some(item)
        }) {
            return Ok(if existing.status == TaskRecordStatus::Working {
                ChildClaim::ExistingWorking
            } else {
                ChildClaim::ExistingTerminal
            });
        }
        let mut locators = self.attempt_locators.lock().unwrap();
        let mut identities = self.attempt_identities.lock().unwrap();
        if tasks.contains_key(rec.id.as_str())
            || locators.contains_key(rec.id.as_str())
            || identities.contains_key(locator.identity.attempt_id.as_str())
            || identities.values().any(|(execution, ordinal, _)| {
                execution == locator.identity.execution_id.as_str()
                    && *ordinal == locator.identity.ordinal
            })
        {
            return Err(BridgeError::StoreFailure);
        }
        let mut record = rec.clone();
        record.batch_id = Some(batch.clone());
        record.item_id = Some(item.to_owned());
        tasks.insert(rec.id.as_str().to_owned(), record);
        locators.insert(rec.id.as_str().to_owned(), locator.clone());
        identities.insert(
            locator.identity.attempt_id.as_str().to_owned(),
            (
                locator.identity.execution_id.as_str().to_owned(),
                locator.identity.ordinal,
                rec.id.as_str().to_owned(),
            ),
        );
        self.birth
            .lock()
            .unwrap()
            .insert(rec.id.as_str().to_owned());
        Ok(ChildClaim::Created)
    }

    async fn cancel_batch_if_working(&self, id: &BatchId, ts: i64) -> Result<bool, BridgeError> {
        let mut g = self.batches.lock().unwrap();
        match g.get_mut(id) {
            Some(row) if row.status == BatchStatus::Working => {
                row.status = BatchStatus::Canceling;
                row.updated_ms = durable_retention_ms(ts);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn settle_batch_if_status(
        &self,
        id: &BatchId,
        expect: BatchStatus,
        new: BatchStatus,
        ts: i64,
    ) -> Result<bool, BridgeError> {
        let mut g = self.batches.lock().unwrap();
        match g.get_mut(id) {
            Some(row) if row.status == expect => {
                row.status = new;
                row.updated_ms = durable_retention_ms(ts);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn fail_batch_if_status(
        &self,
        id: &BatchId,
        expect: BatchStatus,
        error: &str,
        ts: i64,
    ) -> Result<bool, BridgeError> {
        let mut g = self.batches.lock().unwrap();
        match g.get_mut(id) {
            Some(row) if row.status == expect => {
                row.status = BatchStatus::Failed;
                row.error = Some(error.to_string());
                row.updated_ms = durable_retention_ms(ts);
                Ok(true)
            }
            _ => Ok(false),
        }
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
        selection: Option<&crate::domain::EffectiveConfig>,
    ) -> Result<i64, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let artifact_ms = self.retention_now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            Self::bump_last_artifact(row, artifact_ms);
        }
        let seq = self.next_seq(task.as_str());
        let mut g = self.starts.lock().unwrap();
        let key = (task.as_str().to_string(), node.as_str().to_string());
        // Upsert: re-starting the same node is allowed (resume re-emit).
        g.insert(key, (seq, ts));
        let event = crate::orch::OrchEvent {
            v: crate::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: crate::orch::OrchEventKind::NodeStarted {
                node: node.as_str().to_string(),
                selection: selection.cloned(),
            },
        };
        self.journals
            .lock()
            .unwrap()
            .entry(task.as_str().to_string())
            .or_default()
            .push((seq, event));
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
        usage: Option<&crate::orch::UsageSnapshot>,
    ) -> Result<i64, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let key = (task.as_str().to_string(), node.as_str().to_string());
        {
            let g = self.checkpoints.lock().unwrap();
            if g.contains_key(&key) {
                return Err(BridgeError::StoreFailure);
            }
        }
        let artifact_ms = self.retention_now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            Self::bump_last_artifact(row, artifact_ms);
        }
        let seq = self.next_seq(task.as_str());
        // Remove start row for this node (it is no longer in progress).
        {
            let mut sg = self.starts.lock().unwrap();
            sg.remove(&key);
        }
        let mut g = self.checkpoints.lock().unwrap();
        g.insert(key, (output.to_string(), ok, ts, seq, usage.cloned()));
        let event = crate::orch::OrchEvent {
            v: crate::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: crate::orch::OrchEventKind::NodeFinished {
                node: node.as_str().to_string(),
                ok,
                output: output.to_string(),
                usage: usage.cloned(),
                terminal_json: None,
                policy_trigger_json: None,
            },
        };
        self.journals
            .lock()
            .unwrap()
            .entry(task.as_str().to_string())
            .or_default()
            .push((seq, event));
        Ok(seq)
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
        usage: Option<&crate::orch::UsageSnapshot>,
        terminal_json: &str,
        policy_trigger_json: Option<&str>,
    ) -> Result<i64, BridgeError> {
        crate::execution_policy::NodeTerminalV1::decode_canonical(terminal_json.as_bytes())
            .map_err(|_| BridgeError::StoreFailure)?;
        if let Some(trigger) = policy_trigger_json {
            crate::execution_policy::PolicyTriggerV1::decode_canonical(trigger.as_bytes())
                .map_err(|_| BridgeError::StoreFailure)?;
        }

        let _guard = self.journal_fold_guard.lock().unwrap();
        let key = (task.as_str().to_string(), node.as_str().to_string());
        if let Some((stored_output, stored_ok, _stored_ts, stored_seq, stored_usage)) =
            self.checkpoints.lock().unwrap().get(&key).cloned()
        {
            let stored_terminal = self.node_terminals.lock().unwrap().get(&key).cloned();
            let stored_trigger = self.node_policy_triggers.lock().unwrap().get(&key).cloned();
            if stored_output == output
                && stored_ok == ok
                && stored_usage.as_ref() == usage
                && stored_terminal.as_deref() == Some(terminal_json)
                && stored_trigger.as_deref() == policy_trigger_json
            {
                return Ok(stored_seq);
            }
            return Err(BridgeError::StoreFailure);
        }

        {
            let inner = self.inner.lock().unwrap();
            if !inner.contains_key(task.as_str()) {
                return Err(BridgeError::StoreFailure);
            }
        }
        {
            let stored_trigger = self
                .workflow_evidence
                .lock()
                .unwrap()
                .get(task.as_str())
                .and_then(|evidence| evidence.policy_trigger_json.clone());
            if let Some(trigger) = policy_trigger_json {
                if stored_trigger
                    .as_deref()
                    .is_some_and(|stored| stored != trigger)
                {
                    return Err(BridgeError::StoreFailure);
                }
            }
        }
        let artifact_ms = self.retention_now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            Self::bump_last_artifact(row, artifact_ms);
        }
        let seq = self.next_seq(task.as_str());
        self.starts.lock().unwrap().remove(&key);
        self.checkpoints.lock().unwrap().insert(
            key.clone(),
            (output.to_string(), ok, ts, seq, usage.cloned()),
        );
        self.node_terminals
            .lock()
            .unwrap()
            .insert(key.clone(), terminal_json.to_owned());
        if let Some(trigger) = policy_trigger_json {
            self.node_policy_triggers
                .lock()
                .unwrap()
                .insert(key, trigger.to_owned());
            self.workflow_evidence
                .lock()
                .unwrap()
                .entry(task.as_str().to_owned())
                .or_default()
                .policy_trigger_json = Some(trigger.to_owned());
        }
        let event = crate::orch::OrchEvent {
            v: crate::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: crate::orch::OrchEventKind::NodeFinished {
                node: node.as_str().to_string(),
                ok,
                output: output.to_string(),
                usage: usage.cloned(),
                terminal_json: Some(terminal_json.to_owned()),
                policy_trigger_json: policy_trigger_json.map(str::to_owned),
            },
        };
        self.journals
            .lock()
            .unwrap()
            .entry(task.as_str().to_string())
            .or_default()
            .push((seq, event));
        Ok(seq)
    }

    async fn node_terminal_evidence(
        &self,
        task: &TaskId,
    ) -> Result<Vec<NodeTerminalEvidenceV1>, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut evidence = self
            .node_terminals
            .lock()
            .unwrap()
            .iter()
            .filter(|((task_id, _), _)| task_id == task.as_str())
            .map(|((_, node), terminal_json)| {
                Ok(NodeTerminalEvidenceV1 {
                    node: NodeId::parse(node).map_err(|_| BridgeError::StoreFailure)?,
                    terminal_json: terminal_json.clone(),
                })
            })
            .collect::<Result<Vec<_>, BridgeError>>()?;
        evidence.sort_by(|left, right| left.node.cmp(&right.node));
        Ok(evidence)
    }

    async fn reserve_node_terminal_rows_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
        reservation: &crate::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        reservation
            .validate()
            .map_err(|_| BridgeError::StoreFailure)?;
        if reservation.reservation.task_id.as_ref() != Some(task)
            || reservation.reservation.identity.attempt_id != *attempt
        {
            return Err(BridgeError::StoreFailure);
        }
        let _guard = self.journal_fold_guard.lock().unwrap();
        if !self.inner.lock().unwrap().contains_key(task.as_str()) {
            return Err(BridgeError::StoreFailure);
        }
        let reservation_key = (task.as_str().to_owned(), attempt.as_str().to_owned());
        let mut reservations = self.node_v3_reservations.lock().unwrap();
        if reservations.contains_key(&reservation_key) {
            return Err(BridgeError::StoreFailure);
        }
        let mut rows = self.node_terminals_v3.lock().unwrap();
        if reservation.nodes.iter().any(|node| {
            rows.contains_key(&(
                task.as_str().to_owned(),
                attempt.as_str().to_owned(),
                node.node.as_str().to_owned(),
            )) || rows
                .values()
                .any(|row| row.resource_flight_id == node.resource_flight_id.as_str())
        }) {
            return Err(BridgeError::StoreFailure);
        }
        let placeholder = crate::workflow_history::node_primary_placeholder_v3();
        for node in &reservation.nodes {
            let cleanup = crate::execution_policy::NodeCleanupRecordV2::pending(
                node.resource_flight_id.clone(),
            );
            let cleanup_json = String::from_utf8(
                cleanup
                    .encode_canonical()
                    .map_err(|_| BridgeError::StoreFailure)?,
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            rows.insert(
                (
                    task.as_str().to_owned(),
                    attempt.as_str().to_owned(),
                    node.node.as_str().to_owned(),
                ),
                MemoryNodeTerminalV3 {
                    primary_json: placeholder.clone(),
                    cleanup_json,
                    primary_seq: None,
                    cleanup_seq: None,
                    resource_flight_id: node.resource_flight_id.as_str().to_owned(),
                },
            );
        }
        reservations.insert(reservation_key, reservation.clone());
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
        crate::execution_policy::NodePrimaryRecordV3::decode_canonical(primary_json.as_bytes())
            .map_err(|_| BridgeError::StoreFailure)?;
        let _guard = self.journal_fold_guard.lock().unwrap();
        let reservation = self
            .node_v3_reservations
            .lock()
            .unwrap()
            .get(&(task.as_str().to_owned(), attempt.as_str().to_owned()))
            .cloned()
            .ok_or(BridgeError::StoreFailure)?;
        reservation.node(node).ok_or(BridgeError::StoreFailure)?;
        let key = (
            task.as_str().to_owned(),
            attempt.as_str().to_owned(),
            node.as_str().to_owned(),
        );
        let placeholder = crate::workflow_history::node_primary_placeholder_v3();
        {
            let rows = self.node_terminals_v3.lock().unwrap();
            let row = rows.get(&key).ok_or(BridgeError::StoreFailure)?;
            if row.primary_json == primary_json {
                if row.primary_json == placeholder {
                    return Err(BridgeError::StoreFailure);
                }
                return row.primary_seq.ok_or(BridgeError::StoreFailure);
            }
            if row.primary_json != placeholder || row.primary_seq.is_some() {
                return Err(BridgeError::StoreFailure);
            }
        }
        let seq = self.next_seq(task.as_str());
        let mut rows = self.node_terminals_v3.lock().unwrap();
        let row = rows.get_mut(&key).ok_or(BridgeError::StoreFailure)?;
        if row.primary_json != placeholder {
            return Err(BridgeError::StoreFailure);
        }
        row.primary_json = primary_json.to_owned();
        row.primary_seq = Some(seq);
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
        let cleanup =
            crate::execution_policy::NodeCleanupRecordV2::decode_canonical(cleanup_json.as_bytes())
                .map_err(|_| BridgeError::StoreFailure)?;
        if cleanup.cleanup.is_pending() {
            return Err(BridgeError::StoreFailure);
        }
        let _guard = self.journal_fold_guard.lock().unwrap();
        let reservation = self
            .node_v3_reservations
            .lock()
            .unwrap()
            .get(&(task.as_str().to_owned(), attempt.as_str().to_owned()))
            .cloned()
            .ok_or(BridgeError::StoreFailure)?;
        let admitted = reservation
            .node(node)
            .ok_or(BridgeError::StoreFailure)?
            .clone();
        cleanup
            .validate_for_attempt(attempt, &admitted.resource_flight_id)
            .map_err(|_| BridgeError::StoreFailure)?;
        let key = (
            task.as_str().to_owned(),
            attempt.as_str().to_owned(),
            node.as_str().to_owned(),
        );
        {
            let rows = self.node_terminals_v3.lock().unwrap();
            let row = rows.get(&key).ok_or(BridgeError::StoreFailure)?;
            if row.cleanup_json == cleanup_json {
                return row.cleanup_seq.ok_or(BridgeError::StoreFailure);
            }
            let persisted = crate::execution_policy::NodeCleanupRecordV2::decode_canonical(
                row.cleanup_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            if !persisted.cleanup.is_pending() || row.cleanup_seq.is_some() {
                return Err(BridgeError::StoreFailure);
            }
        }
        let seq = self.next_seq(task.as_str());
        let mut rows = self.node_terminals_v3.lock().unwrap();
        let row = rows.get_mut(&key).ok_or(BridgeError::StoreFailure)?;
        if row.cleanup_seq.is_some() {
            return Err(BridgeError::StoreFailure);
        }
        if row.cleanup_json
            != crate::execution_policy::NodeCleanupRecordV2::pending(
                admitted.resource_flight_id.clone(),
            )
            .encode_canonical()
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or(BridgeError::StoreFailure)?
        {
            return Err(BridgeError::StoreFailure);
        }
        row.cleanup_json = cleanup_json.to_owned();
        row.cleanup_seq = Some(seq);
        Ok(seq)
    }

    async fn node_terminal_evidence_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
    ) -> Result<Vec<NodeTerminalEvidenceV3>, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let reservation = self
            .node_v3_reservations
            .lock()
            .unwrap()
            .get(&(task.as_str().to_owned(), attempt.as_str().to_owned()))
            .cloned()
            .ok_or(BridgeError::StoreFailure)?;
        let rows = self.node_terminals_v3.lock().unwrap();
        let mut evidence = Vec::with_capacity(reservation.nodes.len());
        for node in &reservation.nodes {
            let row = rows
                .get(&(
                    task.as_str().to_owned(),
                    attempt.as_str().to_owned(),
                    node.node.as_str().to_owned(),
                ))
                .ok_or(BridgeError::StoreFailure)?;
            let cleanup = crate::execution_policy::NodeCleanupRecordV2::decode_canonical(
                row.cleanup_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            cleanup
                .validate_for_attempt(attempt, &node.resource_flight_id)
                .map_err(|_| BridgeError::StoreFailure)?;
            if row.primary_json == crate::workflow_history::node_primary_placeholder_v3() {
                if row.primary_seq.is_some() || row.cleanup_seq.is_some() {
                    return Err(BridgeError::StoreFailure);
                }
                continue;
            }
            crate::execution_policy::NodePrimaryRecordV3::decode_canonical(
                row.primary_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            if row.primary_seq.is_none() {
                return Err(BridgeError::StoreFailure);
            }
            evidence.push(NodeTerminalEvidenceV3 {
                node: node.node.clone(),
                primary_json: row.primary_json.clone(),
                cleanup_json: row.cleanup_json.clone(),
            });
        }
        Ok(evidence)
    }

    async fn workflow_task_evidence(
        &self,
        task: &TaskId,
    ) -> Result<WorkflowTaskEvidenceV1, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let pending = self
            .pending_terminal
            .lock()
            .unwrap()
            .contains_key(task.as_str());
        let mut evidence = self
            .workflow_evidence
            .lock()
            .unwrap()
            .get(task.as_str())
            .cloned()
            .unwrap_or_default();
        if pending {
            evidence.workflow_outcome = None;
        }
        Ok(evidence)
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
        self.set_terminal_sequenced_inner(task, operation_id, status, result, error, ts, None)
    }
    async fn set_recovery_terminal(
        &self,
        observed: &TaskRecord,
        operation_id: &OperationId,
        status: TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
    ) -> Result<i64, BridgeError> {
        if observed.status != TaskRecordStatus::Working {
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
        status: TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        attempt_id: &crate::ids::AttemptId,
        terminal: &crate::workflow_history::AttemptTerminal,
    ) -> Result<i64, BridgeError> {
        if !status.is_terminal() || terminal.validate().is_err() {
            return Err(BridgeError::StoreFailure);
        }
        let workflow_outcome =
            crate::execution_policy::WorkflowDurableOutcomeV1::parse_closed(&terminal.outcome)
                .ok_or(BridgeError::StoreFailure)?;
        let expected_status = match workflow_outcome {
            crate::execution_policy::WorkflowDurableOutcomeV1::Completed
            | crate::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                TaskRecordStatus::Completed
            }
            crate::execution_policy::WorkflowDurableOutcomeV1::Failed => TaskRecordStatus::Failed,
            crate::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                TaskRecordStatus::Canceled
            }
            crate::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                TaskRecordStatus::Interrupted
            }
        };
        if status != expected_status {
            return Err(BridgeError::StoreFailure);
        }
        let _guard = self.journal_fold_guard.lock().unwrap();
        if let Some(pending) = self
            .pending_terminal
            .lock()
            .unwrap()
            .get(task.as_str())
            .cloned()
        {
            let compatible = pending.attempt_id == *attempt_id
                && pending.terminal == *terminal
                && pending.task.status == status
                && pending.task.result.as_deref() == result
                && pending.task.error.as_deref() == error;
            return compatible
                .then_some(pending.terminal_seq)
                .ok_or(BridgeError::StoreFailure);
        }
        let locator_matches = self
            .attempt_locators
            .lock()
            .unwrap()
            .get(task.as_str())
            .is_some_and(|locator| {
                locator.belongs_to(task) && locator.identity.attempt_id == *attempt_id
            });
        if !locator_matches {
            return Err(BridgeError::StoreFailure);
        }

        let artifact_ms = self.retention_now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            if row.status != TaskRecordStatus::Working {
                return Err(BridgeError::StoreFailure);
            }
            Self::bump_last_artifact(row, artifact_ms);
        }
        // Reserve a unique durable cursor for the exact-attempt marker. Clean
        // summary success leaves this cursor unused; degraded projection emits
        // the marker here and the terminal at the immediately following seq.
        let _marker_seq = self.next_seq(task.as_str());
        let seq = self.next_seq(task.as_str());
        let task_record = {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            row.status = status;
            row.result = result.map(str::to_owned);
            row.error = error.map(str::to_owned);
            row.updated_ms = durable_retention_ms(ts);
            row.clone()
        };
        self.terminal_seqs
            .lock()
            .unwrap()
            .insert(task.as_str().to_owned(), seq);
        self.starts
            .lock()
            .unwrap()
            .retain(|(task_id, _), _| task_id != task.as_str());
        let event = crate::orch::OrchEvent {
            v: crate::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: crate::orch::OrchEventKind::Terminal {
                status: terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_owned(),
            },
        };
        self.journals
            .lock()
            .unwrap()
            .entry(task.as_str().to_owned())
            .or_default()
            .push((seq, event));
        let projection = PendingTerminalProjection {
            task: task_record,
            attempt_id: attempt_id.clone(),
            terminal_seq: seq,
            terminal: terminal.clone(),
        };
        self.pending_terminal
            .lock()
            .unwrap()
            .insert(task.as_str().to_owned(), projection.clone());
        self.terminal_replay
            .lock()
            .unwrap()
            .insert(task.as_str().to_owned(), projection);
        self.workflow_evidence
            .lock()
            .unwrap()
            .entry(task.as_str().to_owned())
            .or_default()
            .workflow_outcome = Some(workflow_outcome);
        Ok(seq)
    }

    #[allow(clippy::too_many_arguments)]
    async fn compare_set_detached_terminal_v3(
        &self,
        task: &TaskId,
        attempt_id: &crate::ids::AttemptId,
        operation_id: &OperationId,
        status: TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        terminal: &crate::workflow_history::AttemptTerminal,
    ) -> Result<DetachedTerminalCas, BridgeError> {
        if !status.is_terminal() || terminal.validate().is_err() {
            return Err(BridgeError::StoreFailure);
        }
        let workflow_outcome =
            crate::execution_policy::WorkflowDurableOutcomeV1::parse_closed(&terminal.outcome)
                .ok_or(BridgeError::StoreFailure)?;
        let expected_status = match workflow_outcome {
            crate::execution_policy::WorkflowDurableOutcomeV1::Completed
            | crate::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                TaskRecordStatus::Completed
            }
            crate::execution_policy::WorkflowDurableOutcomeV1::Failed => TaskRecordStatus::Failed,
            crate::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                TaskRecordStatus::Canceled
            }
            crate::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                TaskRecordStatus::Interrupted
            }
        };
        if status != expected_status {
            return Err(BridgeError::StoreFailure);
        }
        let _guard = self.journal_fold_guard.lock().unwrap();
        let locator_matches = self
            .attempt_locators
            .lock()
            .unwrap()
            .get(task.as_str())
            .is_some_and(|locator| {
                locator.belongs_to(task) && locator.identity.attempt_id == *attempt_id
            });
        if !locator_matches {
            return Ok(DetachedTerminalCas::Conflict);
        }
        let reservation_key = (task.as_str().to_owned(), attempt_id.as_str().to_owned());
        let reservation = match self
            .node_v3_reservations
            .lock()
            .unwrap()
            .get(&reservation_key)
            .cloned()
        {
            Some(reservation) => reservation,
            None => return Ok(DetachedTerminalCas::Conflict),
        };
        let marker = match self
            .atomic_v3_admissions
            .lock()
            .unwrap()
            .get(&reservation_key)
            .cloned()
        {
            Some(marker) => marker,
            None => return Ok(DetachedTerminalCas::Conflict),
        };
        if reservation.validate().is_err()
            || reservation.reservation.task_id.as_ref() != Some(task)
            || reservation.reservation.identity.attempt_id != *attempt_id
            || atomic_v3_roster_json(&reservation).ok().as_deref()
                != Some(marker.roster_json.as_str())
            || self
                .inner
                .lock()
                .unwrap()
                .get(task.as_str())
                .and_then(|row| row.workflow_spec_json.as_deref())
                != Some(marker.workflow_snapshot_json.as_str())
        {
            return Ok(DetachedTerminalCas::Conflict);
        }
        {
            let rows = self.node_terminals_v3.lock().unwrap();
            if rows
                .keys()
                .filter(|(row_task, row_attempt, _)| {
                    row_task == task.as_str() && row_attempt == attempt_id.as_str()
                })
                .count()
                != reservation.nodes.len()
            {
                return Ok(DetachedTerminalCas::Conflict);
            }
            let placeholder = crate::workflow_history::node_primary_placeholder_v3();
            for node in &reservation.nodes {
                let Some(row) = rows.get(&(
                    task.as_str().to_owned(),
                    attempt_id.as_str().to_owned(),
                    node.node.as_str().to_owned(),
                )) else {
                    return Ok(DetachedTerminalCas::Conflict);
                };
                if row.resource_flight_id != node.resource_flight_id.as_str() {
                    return Ok(DetachedTerminalCas::Conflict);
                }
                let cleanup = crate::execution_policy::NodeCleanupRecordV2::decode_canonical(
                    row.cleanup_json.as_bytes(),
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                cleanup
                    .validate_for_attempt(attempt_id, &node.resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
                if row.primary_json == placeholder {
                    if row.primary_seq.is_some() || row.cleanup_seq.is_some() {
                        return Ok(DetachedTerminalCas::Conflict);
                    }
                } else {
                    crate::execution_policy::NodePrimaryRecordV3::decode_canonical(
                        row.primary_json.as_bytes(),
                    )
                    .map_err(|_| BridgeError::StoreFailure)?;
                    if row.primary_seq.is_none() {
                        return Ok(DetachedTerminalCas::Conflict);
                    }
                }
            }
        }
        for replay in [
            self.pending_terminal
                .lock()
                .unwrap()
                .get(task.as_str())
                .cloned(),
            self.terminal_replay
                .lock()
                .unwrap()
                .get(task.as_str())
                .cloned(),
        ] {
            let Some(pending) = replay else {
                continue;
            };
            let compatible = pending.attempt_id == *attempt_id
                && pending.terminal == *terminal
                && pending.task.status == status
                && pending.task.result.as_deref() == result
                && pending.task.error.as_deref() == error;
            return Ok(if compatible {
                DetachedTerminalCas::Replayed {
                    seq: pending.terminal_seq,
                }
            } else {
                DetachedTerminalCas::Conflict
            });
        }
        let artifact_ms = self.retention_now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            if row.status != TaskRecordStatus::Working {
                return Ok(DetachedTerminalCas::Conflict);
            }
            Self::bump_last_artifact(row, artifact_ms);
        }
        let _marker_seq = self.next_seq(task.as_str());
        let seq = self.next_seq(task.as_str());
        let task_record = {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            row.status = status;
            row.result = result.map(str::to_owned);
            row.error = error.map(str::to_owned);
            row.updated_ms = durable_retention_ms(ts);
            row.clone()
        };
        self.terminal_seqs
            .lock()
            .unwrap()
            .insert(task.as_str().to_owned(), seq);
        self.starts
            .lock()
            .unwrap()
            .retain(|(task_id, _), _| task_id != task.as_str());
        let event = crate::orch::OrchEvent {
            v: crate::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: crate::orch::OrchEventKind::Terminal {
                status: terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_owned(),
            },
        };
        self.journals
            .lock()
            .unwrap()
            .entry(task.as_str().to_owned())
            .or_default()
            .push((seq, event));
        let projection = PendingTerminalProjection {
            task: task_record,
            attempt_id: attempt_id.clone(),
            terminal_seq: seq,
            terminal: terminal.clone(),
        };
        self.pending_terminal
            .lock()
            .unwrap()
            .insert(task.as_str().to_owned(), projection.clone());
        self.terminal_replay
            .lock()
            .unwrap()
            .insert(task.as_str().to_owned(), projection);
        self.workflow_evidence
            .lock()
            .unwrap()
            .entry(task.as_str().to_owned())
            .or_default()
            .workflow_outcome = Some(workflow_outcome);
        Ok(DetachedTerminalCas::Applied { seq })
    }

    async fn pending_terminal_projection(
        &self,
        task: &TaskId,
    ) -> Result<Option<PendingTerminalProjection>, BridgeError> {
        Ok(self
            .pending_terminal
            .lock()
            .unwrap()
            .get(task.as_str())
            .cloned())
    }

    async fn pending_terminal_projections(
        &self,
    ) -> Result<Vec<PendingTerminalProjection>, BridgeError> {
        Ok(self
            .pending_terminal
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect())
    }

    async fn mark_terminal_projection_ready(
        &self,
        task: &TaskId,
        attempt_id: &crate::ids::AttemptId,
    ) -> Result<(), BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut pending = self.pending_terminal.lock().unwrap();
        match pending.get(task.as_str()) {
            Some(row) if &row.attempt_id == attempt_id => {
                pending.remove(task.as_str());
                Ok(())
            }
            _ => Err(BridgeError::StoreFailure),
        }
    }

    async fn record_event_sequenced(
        &self,
        task: &TaskId,
        op: &OperationId,
        ts: i64,
        kind: crate::orch::OrchEventKind,
    ) -> Result<i64, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let artifact_ms = self.retention_now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            let row = inner
                .get_mut(task.as_str())
                .ok_or(BridgeError::StoreFailure)?;
            Self::bump_last_artifact(row, artifact_ms);
        }
        let seq = self.next_seq(task.as_str());
        let event = crate::orch::OrchEvent {
            v: crate::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: op.clone(),
            session: None,
            source: None,
            kind,
        };
        self.journals
            .lock()
            .unwrap()
            .entry(task.as_str().to_string())
            .or_default()
            .push((seq, event));
        Ok(seq)
    }

    async fn journal_from(
        &self,
        task: &TaskId,
        after_seq: i64,
    ) -> Result<Vec<crate::orch::OrchEvent>, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let pending_seq = self
            .pending_terminal
            .lock()
            .unwrap()
            .get(task.as_str())
            .map(|pending| pending.terminal_seq);
        let g = self.journals.lock().unwrap();
        let mut out: Vec<crate::orch::OrchEvent> = g
            .get(task.as_str())
            .into_iter()
            .flat_map(|rows| rows.iter())
            .filter(|(seq, _event)| {
                *seq > after_seq && pending_seq.is_none_or(|terminal| *seq < terminal)
            })
            .map(|(seq, event)| {
                let mut event = event.clone();
                event.seq = *seq;
                event
            })
            .collect();
        out.sort_by_key(|event| event.seq);
        Ok(out)
    }

    async fn journal_fold_inputs(&self, task: &TaskId) -> Result<JournalFoldInputs, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut row = {
            let g = self.inner.lock().unwrap();
            g.get(task.as_str())
                .cloned()
                .ok_or(BridgeError::StoreFailure)?
        };
        let cut_seq = {
            let g = self.seq_counters.lock().unwrap();
            *g.get(task.as_str()).unwrap_or(&0)
        };
        let terminal_seq = {
            let g = self.terminal_seqs.lock().unwrap();
            g.get(task.as_str()).copied()
        };
        let pending_seq = self
            .pending_terminal
            .lock()
            .unwrap()
            .get(task.as_str())
            .map(|pending| pending.terminal_seq);
        let terminal_seq = if pending_seq.is_some() {
            row.status = TaskRecordStatus::Working;
            row.result = None;
            row.error = None;
            None
        } else {
            terminal_seq
        };
        let cut_seq = pending_seq.map_or(cut_seq, |seq| seq.saturating_sub(1));
        let complete_from_birth = self.birth.lock().unwrap().contains(task.as_str());
        let mut events: Vec<crate::orch::OrchEvent> = {
            let g = self.journals.lock().unwrap();
            g.get(task.as_str())
                .into_iter()
                .flat_map(|rows| rows.iter())
                .filter(|(seq, _event)| pending_seq.is_none_or(|terminal| *seq < terminal))
                .map(|(seq, event)| {
                    let mut event = event.clone();
                    event.seq = *seq;
                    event
                })
                .collect()
        };
        events.sort_by_key(|event| event.seq);
        Ok(JournalFoldInputs {
            complete_from_birth,
            scalars: JournalScalars {
                status: row.status,
                result: row.result,
                error: row.error,
                terminal_seq,
                cut_seq,
            },
            events,
        })
    }

    async fn progress_snapshot(&self, task: &TaskId) -> Result<TaskProgressSnapshot, BridgeError> {
        let _guard = self.journal_fold_guard.lock().unwrap();
        let mut row = {
            let g = self.inner.lock().unwrap();
            g.get(task.as_str())
                .cloned()
                .ok_or(BridgeError::StoreFailure)?
        };
        let cut_seq = {
            let g = self.seq_counters.lock().unwrap();
            *g.get(task.as_str()).unwrap_or(&0)
        };
        let terminal_seq = {
            let g = self.terminal_seqs.lock().unwrap();
            g.get(task.as_str()).copied()
        };
        let pending_seq = self
            .pending_terminal
            .lock()
            .unwrap()
            .get(task.as_str())
            .map(|pending| pending.terminal_seq);
        let terminal_seq = if pending_seq.is_some() {
            row.status = TaskRecordStatus::Working;
            row.result = None;
            row.error = None;
            None
        } else {
            terminal_seq
        };
        let cut_seq = pending_seq.map_or(cut_seq, |seq| seq.saturating_sub(1));
        let mut checkpoints: Vec<(NodeId, String, bool, i64)> = {
            let g = self.checkpoints.lock().unwrap();
            let mut out = Vec::new();
            for ((tid, nid), (output, ok, _ts, seq, _usage)) in g.iter() {
                if tid == task.as_str() {
                    let node = NodeId::parse(nid).map_err(|_| BridgeError::StoreFailure)?;
                    out.push((node, output.clone(), *ok, *seq));
                }
            }
            out
        };
        checkpoints.sort_by_key(|(_n, _o, _ok, seq)| *seq);
        let starts: Vec<(NodeId, i64)> = {
            let g = self.starts.lock().unwrap();
            let mut out = Vec::new();
            for ((tid, nid), (seq, _ts)) in g.iter() {
                if tid == task.as_str() {
                    let node = NodeId::parse(nid).map_err(|_| BridgeError::StoreFailure)?;
                    out.push((node, *seq));
                }
            }
            out
        };
        // Ensure cut_seq >= every seq actually included in the snapshot.  Under the
        // single-writer-per-task model this is almost always a no-op, but a concurrent
        // write between the counter read and the data reads could otherwise produce a
        // snapshot where a checkpoint or start seq exceeds the recorded cut_seq.
        let max_included = checkpoints
            .iter()
            .map(|(_, _, _, s)| *s)
            .chain(starts.iter().map(|(_, s)| *s))
            .chain(terminal_seq)
            .max()
            .unwrap_or(0);
        let cut_seq = cut_seq.max(max_included);
        Ok(TaskProgressSnapshot {
            status: row.status,
            result: row.result,
            error: row.error,
            checkpoints,
            starts,
            terminal_seq,
            cut_seq,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_policy::{
        ControlEventIdV1, FanOutPolicyNameV1, NodeCleanupDispositionV1, NodeCleanupV1,
        NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
    };
    use crate::ids::{AttemptId, BatchId, ContextId, NodeId, OperationId, TurnId};
    use crate::orch::{OrchEvent, OrchEventKind, TerminalUsage, UsageCost, UsageSnapshot, ORCH_V};
    use crate::ports::{TraceParent, TurnContext, TurnOutcome};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn turn_ctx(turn: &str, session: &str, task: Option<&str>, attempt: u32) -> TurnContext {
        TurnContext {
            turn_id: TurnId::parse(turn).unwrap(),
            session_id: ContextId::parse(session).unwrap(),
            task_id: task.map(|t| TaskId::parse(t).unwrap()),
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

    #[allow(clippy::too_many_arguments)]
    async fn write_finished_turn(
        store: &MemoryTaskStore,
        turn: &str,
        session: &str,
        task: Option<&str>,
        completed_ms: i64,
        input: u64,
        output: u64,
        cost: Option<(&str, f64)>,
    ) {
        let ctx = turn_ctx(turn, session, task, 0);
        store
            .upsert_turn_finished(&TurnLogFinished {
                ctx: ctx.clone(),
                started_ms: completed_ms - 10,
                completed_ms,
                latency: Duration::from_millis(10),
                ttft: None,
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
                        total_tokens: input + output + 999,
                        input_tokens: Some(input),
                        output_tokens: Some(output),
                        thought_tokens: Some(3),
                        cached_read_tokens: None,
                        cached_write_tokens: Some(5),
                    }),
                    at_ms: completed_ms,
                }),
            })
            .await
            .unwrap();
    }

    fn usage_snapshot(input: u64, output: u64, at_ms: i64) -> UsageSnapshot {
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

    fn finished_row(ctx: TurnContext, completed_ms: i64) -> TurnLogFinished {
        TurnLogFinished {
            ctx,
            started_ms: completed_ms - 10,
            completed_ms,
            latency: Duration::from_millis(10),
            ttft: None,
            outcome: TurnOutcome::Success,
        }
    }

    fn rec(id: &str, ms: i64) -> TaskRecord {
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
    #[derive(Default)]
    struct DefaultAtomicMethodStore {
        create_calls: std::sync::atomic::AtomicUsize,
        child_claim_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl HarvestAuditStore for DefaultAtomicMethodStore {
        fn retains_audit_records(&self) -> bool {
            false
        }

        async fn commit_bundle(
            &self,
            _raw: HarvestRawRecordV1,
            _decision: HarvestSanitizationDecisionV1,
        ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
            Ok(HarvestAuditCommit::Inserted)
        }

        async fn get_by_audit_id(
            &self,
            _audit_id: &str,
        ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            Ok(None)
        }

        async fn get_by_attempt_key(
            &self,
            _run_id: &str,
            _node_id: &str,
            _attempt_id: u32,
            _turn_id: &str,
        ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            Ok(None)
        }

        async fn list_by_task_id(
            &self,
            _task_id: &str,
            _after_audit_id: Option<&str>,
            _limit: u32,
        ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            Ok(Vec::new())
        }
    }

    #[async_trait::async_trait]
    impl TaskStore for DefaultAtomicMethodStore {
        async fn create(&self, _rec: &TaskRecord) -> Result<(), BridgeError> {
            self.create_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn set_terminal(
            &self,
            _id: &TaskId,
            _status: TaskRecordStatus,
            _result: Option<&str>,
            _error: Option<&str>,
            _updated_ms: i64,
        ) -> Result<(), BridgeError> {
            Err(BridgeError::StoreFailure)
        }

        async fn get(&self, _id: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
            Ok(None)
        }

        async fn list(&self, _limit: usize) -> Result<Vec<TaskRecord>, BridgeError> {
            Ok(Vec::new())
        }

        async fn sweep_interrupted(&self, _updated_ms: i64) -> Result<u64, BridgeError> {
            Ok(0)
        }

        async fn cancel_if_working(
            &self,
            _id: &TaskId,
            _updated_ms: i64,
        ) -> Result<bool, BridgeError> {
            Ok(false)
        }

        async fn put_node_checkpoint(
            &self,
            _task: &TaskId,
            _node: &NodeId,
            _output: &str,
            _ok: bool,
            _ts: i64,
        ) -> Result<(), BridgeError> {
            Err(BridgeError::StoreFailure)
        }

        async fn node_checkpoints(
            &self,
            _task: &TaskId,
        ) -> Result<Vec<(NodeId, String, bool, Option<UsageSnapshot>)>, BridgeError> {
            Ok(Vec::new())
        }

        async fn claim_resume_attempt(
            &self,
            _task: &TaskId,
            _cap: u32,
            _now_ms: i64,
        ) -> Result<ResumeClaim, BridgeError> {
            Err(BridgeError::StoreFailure)
        }

        async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
            Ok(Vec::new())
        }

        async fn claim_batch_child(
            &self,
            _batch: &BatchId,
            _item: &str,
            _rec: &TaskRecord,
        ) -> Result<ChildClaim, BridgeError> {
            self.child_claim_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ChildClaim::Created)
        }

        async fn record_node_started(
            &self,
            _task: &TaskId,
            _node: &NodeId,
            _operation_id: &OperationId,
            _ts: i64,
        ) -> Result<i64, BridgeError> {
            Err(BridgeError::StoreFailure)
        }

        async fn put_node_checkpoint_sequenced(
            &self,
            _task: &TaskId,
            _node: &NodeId,
            _operation_id: &OperationId,
            _output: &str,
            _ok: bool,
            _ts: i64,
            _usage: Option<&UsageSnapshot>,
        ) -> Result<i64, BridgeError> {
            Err(BridgeError::StoreFailure)
        }

        async fn set_terminal_sequenced(
            &self,
            _task: &TaskId,
            _operation_id: &OperationId,
            _status: TaskRecordStatus,
            _result: Option<&str>,
            _error: Option<&str>,
            _ts: i64,
        ) -> Result<i64, BridgeError> {
            Err(BridgeError::StoreFailure)
        }

        async fn journal_from(
            &self,
            _task: &TaskId,
            _after_seq: i64,
        ) -> Result<Vec<OrchEvent>, BridgeError> {
            Ok(Vec::new())
        }

        async fn progress_snapshot(
            &self,
            _task: &TaskId,
        ) -> Result<TaskProgressSnapshot, BridgeError> {
            Err(BridgeError::StoreFailure)
        }
    }

    #[tokio::test]
    async fn non_atomic_task_store_defaults_fail_before_primary_mutation() {
        let store = DefaultAtomicMethodStore::default();
        let identity = crate::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        let locator = TaskAttemptLocator {
            identity,
            telemetry_unavailable: None,
        };
        let record = rec(task.as_str(), 1);

        assert!(store
            .create_with_attempt_locator(&record, &locator)
            .await
            .is_err());
        assert_eq!(
            store.create_calls.load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        let batch = BatchId::parse("batch-atomic-default").unwrap();
        let child = batch_child_record(&task, &batch, "item-1");
        assert!(store
            .claim_batch_child_with_locator(&batch, "item-1", &child, &locator)
            .await
            .is_err());
        assert_eq!(
            store
                .child_claim_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            store.pending_terminal_projections().await,
            Err(BridgeError::StoreFailure),
            "a store without a durable recovery scan must fail the serving gate closed"
        );
        assert_eq!(
            store.get_attempt_locator(&task).await,
            Err(BridgeError::StoreFailure),
            "unsupported identity reads must not fabricate an absent locator"
        );
        assert_eq!(
            store.pending_terminal_projection(&task).await,
            Err(BridgeError::StoreFailure),
            "unsupported recovery reads must not fabricate an absent projection"
        );
    }

    fn harvest_raw_record(
        audit_id: &str,
        task_id: &str,
        run_id: &str,
        node_id: &str,
        attempt_id: u32,
        turn_id: &str,
        raw_body: &str,
    ) -> crate::harvest::HarvestRawRecordV1 {
        crate::harvest::HarvestRawRecordV1 {
            schema_version: crate::harvest::HARVEST_SCHEMA_VERSION,
            audit_id: audit_id.to_string(),
            task_id: task_id.to_string(),
            run_id: run_id.to_string(),
            node_id: node_id.to_string(),
            attempt_id,
            turn_id: turn_id.to_string(),
            backend_id: "codex".to_string(),
            producer_id: "codex:model".to_string(),
            declared_capability: crate::attestation::PrefixAttestationCapability::unsupported(
                crate::attestation::CapabilityUnavailableReason::BackendDeclaredIncapable,
            ),
            raw_body: raw_body.to_string(),
            raw_len_bytes: raw_body.len() as u64,
            raw_body_sha256: [1_u8; 32],
            prefix_attestation: crate::attestation::PrefixAttestationStatus::unavailable(
                "codex:model",
                turn_id,
                crate::attestation::NoAttestationReason::BackendDeclaredIncapable,
            ),
            provenance_sha256: [2_u8; 32],
        }
    }

    fn harvest_decision(
        raw: &crate::harvest::HarvestRawRecordV1,
        decision: crate::harvest::HarvestDecision,
    ) -> crate::harvest::HarvestSanitizationDecisionV1 {
        crate::harvest::HarvestSanitizationDecisionV1 {
            schema_version: crate::harvest::HARVEST_SCHEMA_VERSION,
            audit_id: raw.audit_id.clone(),
            mode: crate::attestation::HarvestSanitizationMode::AttestedPrefixV1,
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
            suspicious_threshold_percent: crate::harvest::SUSPICIOUS_THRESHOLD_PERCENT,
        }
    }

    #[tokio::test]
    async fn memory_harvest_audit_retries_are_idempotent_and_queryable() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 44));
        let raw = harvest_raw_record(
            "apc1_audit_001",
            "task-harvest",
            "run-harvest",
            "node-a",
            0,
            "turn-harvest",
            "deliverable",
        );
        let decision = harvest_decision(&raw, crate::harvest::HarvestDecision::KeptNoAttestation);

        assert_eq!(
            crate::harvest::HarvestAuditStore::commit_bundle(&store, raw.clone(), decision.clone())
                .await
                .unwrap(),
            crate::harvest::HarvestAuditCommit::Inserted
        );
        assert_eq!(
            crate::harvest::HarvestAuditStore::commit_bundle(&store, raw.clone(), decision.clone())
                .await
                .unwrap(),
            crate::harvest::HarvestAuditCommit::AlreadyPresentIdentical
        );

        let by_id = crate::harvest::HarvestAuditStore::get_by_audit_id(&store, "apc1_audit_001")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_id.created_at_ms, 44);
        assert_eq!(by_id.raw, raw);
        assert_eq!(by_id.decision, decision);

        let by_attempt = crate::harvest::HarvestAuditStore::get_by_attempt_key(
            &store,
            "run-harvest",
            "node-a",
            0,
            "turn-harvest",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(by_attempt.raw.audit_id, "apc1_audit_001");
    }

    #[tokio::test]
    async fn memory_harvest_audit_rejects_attempt_rewrite() {
        let store = MemoryTaskStore::new();
        let raw = harvest_raw_record(
            "apc1_audit_001",
            "task-harvest",
            "run-harvest",
            "node-a",
            0,
            "turn-harvest",
            "deliverable",
        );
        let decision = harvest_decision(&raw, crate::harvest::HarvestDecision::KeptNoAttestation);
        crate::harvest::HarvestAuditStore::commit_bundle(&store, raw, decision)
            .await
            .unwrap();

        let rewritten = harvest_raw_record(
            "apc1_audit_002",
            "task-harvest",
            "run-harvest",
            "node-a",
            0,
            "turn-harvest",
            "rewritten deliverable",
        );
        let rewritten_decision = harvest_decision(
            &rewritten,
            crate::harvest::HarvestDecision::KeptNoAttestation,
        );
        let err =
            crate::harvest::HarvestAuditStore::commit_bundle(&store, rewritten, rewritten_decision)
                .await
                .unwrap_err();

        assert!(matches!(
            err,
            crate::harvest::HarvestAuditStoreError::IntegrityConflict { audit_id }
                if audit_id == "apc1_audit_002"
        ));
    }

    #[tokio::test]
    async fn memory_harvest_audit_lists_by_task_with_cursor() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 44));
        for (audit_id, task_id, run_id) in [
            ("apc1_audit_001", "task-harvest", "run-harvest-a"),
            ("apc1_audit_002", "task-harvest", "run-harvest-b"),
            ("apc1_audit_003", "other-task", "run-harvest-c"),
        ] {
            let raw = harvest_raw_record(
                audit_id,
                task_id,
                run_id,
                audit_id,
                0,
                audit_id,
                "deliverable",
            );
            let decision =
                harvest_decision(&raw, crate::harvest::HarvestDecision::KeptNoAttestation);
            crate::harvest::HarvestAuditStore::commit_bundle(&store, raw, decision)
                .await
                .unwrap();
        }

        let rows =
            crate::harvest::HarvestAuditStore::list_by_task_id(&store, "task-harvest", None, 10)
                .await
                .unwrap();
        assert_eq!(
            rows.iter()
                .map(|bundle| bundle.raw.audit_id.as_str())
                .collect::<Vec<_>>(),
            ["apc1_audit_001", "apc1_audit_002"]
        );
        assert_eq!(
            rows.iter()
                .map(|bundle| bundle.raw.run_id.as_str())
                .collect::<Vec<_>>(),
            ["run-harvest-a", "run-harvest-b"]
        );

        let rows = crate::harvest::HarvestAuditStore::list_by_task_id(
            &store,
            "task-harvest",
            Some("apc1_audit_001"),
            10,
        )
        .await
        .unwrap();
        assert_eq!(
            rows.iter()
                .map(|bundle| bundle.raw.audit_id.as_str())
                .collect::<Vec<_>>(),
            ["apc1_audit_002"]
        );

        let rows = crate::harvest::HarvestAuditStore::list_by_task_id(
            &store,
            "task-harvest",
            Some("apc1_missing"),
            10,
        )
        .await
        .unwrap();
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn memory_harvest_audit_rejects_mismatched_bundle_ids() {
        let store = MemoryTaskStore::new();
        let raw = harvest_raw_record(
            "apc1_audit_001",
            "task-harvest",
            "run-harvest",
            "node-a",
            0,
            "turn-harvest",
            "deliverable",
        );
        let mut decision =
            harvest_decision(&raw, crate::harvest::HarvestDecision::KeptNoAttestation);
        decision.audit_id = "apc1_audit_002".to_string();

        let err = crate::harvest::HarvestAuditStore::commit_bundle(&store, raw, decision)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            crate::harvest::HarvestAuditStoreError::Encoding(message)
                if message.contains("audit_id")
        ));
    }

    #[tokio::test]
    async fn usage_finalized_some_updates_usage_and_barrier_atomically() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 12_345));
        let ctx = turn_ctx("turn-final-usage", "ctx-final-usage", None, 0);
        store
            .upsert_turn_finished(&finished_row(ctx.clone(), 200))
            .await
            .unwrap();

        store
            .finalize_turn_usage(&TurnLogFinalized {
                ctx: ctx.clone(),
                finalization: TurnUsageFinalization::Usage(usage_snapshot(5, 7, 1)),
            })
            .await
            .unwrap();

        let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
        assert_eq!(row.input_tokens, Some(5));
        assert_eq!(row.output_tokens, Some(7));
        assert_eq!(row.thought_tokens, Some(1));
        assert_eq!(row.cached_read_tokens, Some(2));
        assert_eq!(row.cached_write_tokens, Some(3));
        assert_eq!(row.cost_amount, Some(0.42));
        assert_eq!(row.cost_currency.as_deref(), Some("USD"));
        assert_eq!(row.usage_finalized_ms, Some(12_345));
        assert_eq!(row.usage_finalization_kind, "usage");
    }

    #[tokio::test]
    async fn usage_finalization_uses_persistence_time_not_old_event_time() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 86_400_001));
        let ctx = turn_ctx("turn-persist-time", "ctx-persist-time", None, 0);
        store
            .upsert_turn_finished(&finished_row(ctx.clone(), 200))
            .await
            .unwrap();

        store
            .finalize_turn_usage(&TurnLogFinalized {
                ctx: ctx.clone(),
                finalization: TurnUsageFinalization::Usage(usage_snapshot(5, 7, 1)),
            })
            .await
            .unwrap();

        let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
        assert_eq!(row.usage_finalized_ms, Some(86_400_001));
        assert_ne!(row.usage_finalized_ms, Some(1));
    }

    #[tokio::test]
    async fn usage_finalized_none_sets_no_usage_barrier() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 12_346));
        let ctx = turn_ctx("turn-final-none", "ctx-final-none", None, 0);
        store
            .upsert_turn_finished(&finished_row(ctx.clone(), 200))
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
    async fn usage_finalization_invalid_clock_uses_never_eligible_timestamp() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 0));
        let ctx = turn_ctx("turn-final-zero", "ctx-final-zero", None, 0);
        store
            .upsert_turn_finished(&finished_row(ctx.clone(), 200))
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
    async fn no_usage_finalization_rejects_existing_usage_columns() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 12_347));
        let ctx = turn_ctx("turn-final-contradict", "ctx-final-contradict", None, 0);
        store
            .upsert_turn_finished(&finished_row(ctx.clone(), 200))
            .await
            .unwrap();
        {
            let mut rows = store.turn_log.lock().unwrap();
            rows.get_mut(ctx.turn_id.as_str()).unwrap().input_tokens = Some(1);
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
    async fn turn_finished_upsert_does_not_clear_finalization() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 12_348));
        let ctx = turn_ctx("turn-final-replay", "ctx-final-replay", None, 0);
        let first = finished_row(ctx.clone(), 200);
        store.upsert_turn_finished(&first).await.unwrap();
        store
            .finalize_turn_usage(&TurnLogFinalized {
                ctx: ctx.clone(),
                finalization: TurnUsageFinalization::NoUsage,
            })
            .await
            .unwrap();

        store
            .upsert_turn_finished(&finished_row(ctx.clone(), 250))
            .await
            .unwrap();
        let row = store.turn_log_row(&ctx.turn_id).await.unwrap().unwrap();
        assert_eq!(row.usage_finalized_ms, Some(12_348));
        assert_eq!(row.usage_finalization_kind, "no_usage");
    }

    #[tokio::test]
    async fn turn_finished_task_linked_bumps_artifact_recency() {
        let store = MemoryTaskStore::with_clock(Arc::new(|| 50_000));
        let task = TaskId::parse("task-recency-finish").unwrap();
        store.create(&rec(task.as_str(), 1)).await.unwrap();
        let ctx = turn_ctx(
            "turn-recency-finish",
            "ctx-recency-finish",
            Some(task.as_str()),
            0,
        );

        store
            .upsert_turn_finished(&finished_row(ctx, 200))
            .await
            .unwrap();

        let row = store.get(&task).await.unwrap().unwrap();
        assert_eq!(row.last_artifact_ms, Some(50_000));
    }

    #[tokio::test]
    async fn finalize_turn_usage_task_linked_bumps_artifact_recency() {
        let clock = Arc::new(AtomicI64::new(60_000));
        let store = MemoryTaskStore::with_clock({
            let clock = Arc::clone(&clock);
            Arc::new(move || clock.load(Ordering::SeqCst))
        });
        let task = TaskId::parse("task-recency-finalize").unwrap();
        store.create(&rec(task.as_str(), 1)).await.unwrap();
        let ctx = turn_ctx(
            "turn-recency-finalize",
            "ctx-recency-finalize",
            Some(task.as_str()),
            0,
        );
        store
            .upsert_turn_finished(&finished_row(ctx.clone(), 200))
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

    #[test]
    fn batch_id_parses_nonempty() {
        assert!(crate::ids::BatchId::parse("batch-abc").is_ok());
        assert!(crate::ids::BatchId::parse("").is_err());
    }

    #[test]
    fn batch_status_serde_roundtrip() {
        for s in [
            BatchStatus::Working,
            BatchStatus::Completed,
            BatchStatus::Canceling,
            BatchStatus::Canceled,
            BatchStatus::Failed,
        ] {
            let j = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<BatchStatus>(&j).unwrap(), s);
        }
    }

    #[test]
    fn task_record_batch_fields_default_none() {
        let rec = rec("task-1", 0);
        assert!(rec.batch_id.is_none() && rec.item_id.is_none());
    }

    #[tokio::test]
    async fn memory_batch_roundtrip_and_claim_and_cas() {
        let s = MemoryTaskStore::new();
        let bid = BatchId::parse("b1").unwrap();
        s.create_batch(&sample_batch(&bid, BatchStatus::Working, 2, 0))
            .await
            .unwrap();
        assert_eq!(
            s.get_batch(&bid).await.unwrap().unwrap().status,
            BatchStatus::Working
        );
        assert_eq!(s.active_batches().await.unwrap().len(), 1);

        let t1 = TaskId::parse("t1").unwrap();
        let rec = batch_child_record(&t1, &bid, "item-a");
        assert_eq!(
            s.claim_batch_child(&bid, "item-a", &rec).await.unwrap(),
            ChildClaim::Created
        );
        let t2 = TaskId::parse("t2").unwrap();
        let rec2 = batch_child_record(&t2, &bid, "item-a");
        assert_eq!(
            s.claim_batch_child(&bid, "item-a", &rec2).await.unwrap(),
            ChildClaim::ExistingWorking
        );
        assert_eq!(s.batch_children(&bid).await.unwrap().len(), 1);

        assert!(s
            .settle_batch_if_status(&bid, BatchStatus::Working, BatchStatus::Completed, 1)
            .await
            .unwrap());
        assert!(!s.cancel_batch_if_working(&bid, 2).await.unwrap());
    }

    #[tokio::test]
    async fn memory_fail_batch_if_status() {
        let s = MemoryTaskStore::new();
        let bid = BatchId::parse("b-fail").unwrap();
        s.create_batch(&sample_batch(&bid, BatchStatus::Working, 1, 0))
            .await
            .unwrap();

        assert!(s
            .fail_batch_if_status(&bid, BatchStatus::Working, "bad plan", 7)
            .await
            .unwrap());
        let got = s.get_batch(&bid).await.unwrap().unwrap();
        assert_eq!(got.status, BatchStatus::Failed);
        assert_eq!(got.error.as_deref(), Some("bad plan"));
        assert_eq!(got.updated_ms, 7);
        assert!(!s
            .fail_batch_if_status(&bid, BatchStatus::Working, "ignored", 8)
            .await
            .unwrap());
        assert_eq!(
            s.get_batch(&bid).await.unwrap().unwrap().error.as_deref(),
            Some("bad plan")
        );
    }

    #[test]
    fn fold_collapses_started_then_finished() {
        let op = OperationId::parse("op-t").unwrap();
        let ev = |seq, kind| OrchEvent {
            v: ORCH_V,
            seq,
            ts_ms: 0,
            operation_id: op.clone(),
            session: None,
            source: None,
            kind,
        };
        let events = vec![
            ev(
                1,
                OrchEventKind::NodeStarted {
                    node: "a".into(),
                    selection: None,
                },
            ),
            ev(
                2,
                OrchEventKind::NodeFinished {
                    node: "a".into(),
                    ok: true,
                    output: "oA".into(),
                    usage: None,
                    terminal_json: None,
                    policy_trigger_json: None,
                },
            ),
            ev(
                3,
                OrchEventKind::NodeStarted {
                    node: "b".into(),
                    selection: None,
                },
            ),
        ];
        let scalars = JournalScalars {
            status: TaskRecordStatus::Working,
            result: None,
            error: None,
            terminal_seq: None,
            cut_seq: 3,
        };
        let snap = fold_journal_to_snapshot(&events, &scalars).unwrap();
        assert_eq!(
            snap.checkpoints
                .iter()
                .map(|c| (c.0.as_str().to_string(), c.3))
                .collect::<Vec<_>>(),
            vec![("a".into(), 2)]
        );
        assert_eq!(
            snap.starts
                .iter()
                .map(|s| (s.0.as_str().to_string(), s.1))
                .collect::<Vec<_>>(),
            vec![("b".into(), 3)]
        );
        assert_eq!(snap.cut_seq, 3);
    }

    #[test]
    fn fold_repeated_start_keeps_latest_only() {
        let op = OperationId::parse("op-t").unwrap();
        let ev = |seq, kind| OrchEvent {
            v: ORCH_V,
            seq,
            ts_ms: 0,
            operation_id: op.clone(),
            session: None,
            source: None,
            kind,
        };
        let events = vec![
            ev(
                1,
                OrchEventKind::NodeStarted {
                    node: "a".into(),
                    selection: None,
                },
            ),
            ev(
                4,
                OrchEventKind::NodeStarted {
                    node: "a".into(),
                    selection: None,
                },
            ),
        ];
        let scalars = JournalScalars {
            status: TaskRecordStatus::Working,
            result: None,
            error: None,
            terminal_seq: None,
            cut_seq: 4,
        };
        let snap = fold_journal_to_snapshot(&events, &scalars).unwrap();
        assert_eq!(
            snap.starts
                .iter()
                .map(|s| (s.0.as_str().to_string(), s.1))
                .collect::<Vec<_>>(),
            vec![("a".into(), 4)]
        );
    }

    #[test]
    fn task_record_status_maps_total() {
        use crate::orch::TerminalStatus;
        assert!(matches!(
            terminal_status_from_record(&TaskRecordStatus::Completed),
            TerminalStatus::Completed
        ));
        assert!(matches!(
            terminal_status_from_record(&TaskRecordStatus::Canceled),
            TerminalStatus::Canceled
        ));
        for s in [
            TaskRecordStatus::Failed,
            TaskRecordStatus::Interrupted,
            TaskRecordStatus::Working,
        ] {
            assert!(matches!(
                terminal_status_from_record(&s),
                TerminalStatus::Failed { .. }
            ));
        }
    }

    #[tokio::test]
    async fn create_get_roundtrip_then_set_terminal() {
        let s = MemoryTaskStore::new();
        let id = TaskId::parse("t-a").unwrap();
        s.create(&rec("t-a", 10)).await.unwrap();
        assert_eq!(
            s.get(&id).await.unwrap().unwrap().status,
            TaskRecordStatus::Working
        );
        s.set_terminal(&id, TaskRecordStatus::Completed, Some("OUT"), None, 20)
            .await
            .unwrap();
        let got = s.get(&id).await.unwrap().unwrap();
        assert_eq!(got.status, TaskRecordStatus::Completed);
        assert_eq!(got.result.as_deref(), Some("OUT"));
        assert_eq!(got.updated_ms, 20);
    }

    #[tokio::test]
    async fn create_is_non_clobbering() {
        let s = MemoryTaskStore::new();
        s.create(&rec("dup", 1)).await.unwrap();
        assert!(s.create(&rec("dup", 2)).await.is_err());
    }

    #[tokio::test]
    async fn list_is_newest_first_and_limited() {
        let s = MemoryTaskStore::new();
        s.create(&rec("old", 1)).await.unwrap();
        s.create(&rec("new", 5)).await.unwrap();
        let got = s.list(1).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id.as_str(), "new");
    }

    #[tokio::test]
    async fn sweep_flips_only_working() {
        let s = MemoryTaskStore::new();
        s.create(&rec("w", 1)).await.unwrap();
        let done = TaskId::parse("done").unwrap();
        s.create(&rec("done", 1)).await.unwrap();
        s.set_terminal(&done, TaskRecordStatus::Completed, Some("x"), None, 2)
            .await
            .unwrap();
        let n = s.sweep_interrupted(99).await.unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            s.get(&TaskId::parse("w").unwrap())
                .await
                .unwrap()
                .unwrap()
                .status,
            TaskRecordStatus::Interrupted
        );
        assert_eq!(
            s.get(&done).await.unwrap().unwrap().status,
            TaskRecordStatus::Completed
        );
    }

    #[tokio::test]
    async fn cancel_if_working_guards_against_clobber() {
        let s = MemoryTaskStore::new();
        // Working row → flips to Canceled, returns true.
        let w = TaskId::parse("w").unwrap();
        s.create(&rec("w", 1)).await.unwrap();
        assert!(s.cancel_if_working(&w, 7).await.unwrap());
        assert_eq!(
            s.get(&w).await.unwrap().unwrap().status,
            TaskRecordStatus::Canceled
        );
        // Already-terminal row → no-op, returns false, result preserved (the M1 race guard).
        let c = TaskId::parse("c").unwrap();
        s.create(&rec("c", 1)).await.unwrap();
        s.set_terminal(&c, TaskRecordStatus::Completed, Some("KEEP"), None, 2)
            .await
            .unwrap();
        assert!(!s.cancel_if_working(&c, 9).await.unwrap());
        let got = s.get(&c).await.unwrap().unwrap();
        assert_eq!(got.status, TaskRecordStatus::Completed);
        assert_eq!(got.result.as_deref(), Some("KEEP"));
        // Missing row → false.
        assert!(!s
            .cancel_if_working(&TaskId::parse("nope").unwrap(), 9)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn node_checkpoints_roundtrip_and_claim() {
        let s = MemoryTaskStore::new();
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
        s.put_node_checkpoint(&t, &NodeId::parse("codex").unwrap(), "OUT", true, 2)
            .await
            .unwrap();
        let cps = s.node_checkpoints(&t).await.unwrap();
        assert_eq!(cps.len(), 1);
        assert_eq!(cps[0].1, "OUT");
        assert!(matches!(
            s.claim_resume_attempt(&t, 2, 9).await.unwrap(),
            ResumeClaim::Resumable { attempt: 1 }
        ));
        assert!(matches!(
            s.claim_resume_attempt(&t, 2, 9).await.unwrap(),
            ResumeClaim::Resumable { attempt: 2 }
        ));
        assert!(matches!(
            s.claim_resume_attempt(&t, 2, 9).await.unwrap(),
            ResumeClaim::Exhausted
        ));
        let wt = s.working_tasks().await.unwrap();
        assert_eq!(wt.len(), 1);
        assert_eq!(wt[0].input, "DIFF");
    }

    #[tokio::test]
    async fn put_checkpoint_duplicate_node_errors() {
        let s = MemoryTaskStore::new();
        let t = TaskId::parse("t-dup").unwrap();
        s.create(&rec("t-dup", 1)).await.unwrap();
        let node = NodeId::parse("codex").unwrap();
        // First write succeeds.
        s.put_node_checkpoint(&t, &node, "OUT1", true, 10)
            .await
            .unwrap();
        // Second write for the same (task, node) must be an error (write-once).
        let res = s.put_node_checkpoint(&t, &node, "OUT2", true, 20).await;
        assert!(
            res.is_err(),
            "expected Err on duplicate (task, node) checkpoint write"
        );
        // The original checkpoint is unchanged.
        let cps = s.node_checkpoints(&t).await.unwrap();
        assert_eq!(cps.len(), 1);
        assert_eq!(cps[0].1, "OUT1");
    }

    #[tokio::test]
    async fn put_checkpoint_unknown_task_errors() {
        let s = MemoryTaskStore::new();
        let unknown = TaskId::parse("does-not-exist").unwrap();
        let result = s
            .put_node_checkpoint(&unknown, &NodeId::parse("node-a").unwrap(), "OUT", true, 1)
            .await;
        assert!(result.is_err(), "expected Err for unknown task id");
    }

    #[tokio::test]
    async fn seq_methods_roundtrip_memory() {
        let s = MemoryTaskStore::new();
        let t = TaskId::parse("t").unwrap();
        s.create(&rec("t", 1)).await.unwrap(); // use the EXISTING helper for a Working TaskRecord
        let op = OperationId::parse("op-t").unwrap();
        let s1 = s
            .record_node_started(&t, &NodeId::parse("a").unwrap(), &op, 1)
            .await
            .unwrap();
        let s2 = s
            .put_node_checkpoint_sequenced(
                &t,
                &NodeId::parse("a").unwrap(),
                &op,
                "OUT",
                true,
                2,
                None,
            )
            .await
            .unwrap();
        assert!(s2 > s1, "seq is monotonic");
        // Fix 4a: checkpoint carries the allocated seq.
        let snap = s.progress_snapshot(&t).await.unwrap();
        assert_eq!(
            snap.checkpoints[0].3, s2,
            "checkpoint carries its allocated seq"
        );
        let s3 = s
            .set_terminal_sequenced(&t, &op, TaskRecordStatus::Completed, Some("R"), None, 3)
            .await
            .unwrap();
        assert!(s3 > s2);
        let snap = s.progress_snapshot(&t).await.unwrap();
        assert_eq!(snap.cut_seq, s3);
        assert_eq!(snap.terminal_seq, Some(s3));
        assert_eq!(snap.checkpoints.len(), 1);
        assert!(
            snap.starts.is_empty(),
            "the start row was cleared on finish"
        );
        // idempotent re-start (resume re-emit): no error, new seq
        s.create(&rec("t2", 1)).await.unwrap();
        let t2 = TaskId::parse("t2").unwrap();
        let op2 = OperationId::parse("op-t2").unwrap();
        let a = s
            .record_node_started(&t2, &NodeId::parse("x").unwrap(), &op2, 1)
            .await
            .unwrap();
        let b = s
            .record_node_started(&t2, &NodeId::parse("x").unwrap(), &op2, 2)
            .await
            .unwrap();
        assert!(b > a, "re-start upserts a fresh seq, no PK error");
        // Fix 4b: mid-flight check — record_node_started on a fresh task, then snapshot.
        s.create(&rec("t3", 1)).await.unwrap();
        let t3 = TaskId::parse("t3").unwrap();
        let op3 = OperationId::parse("op-t3").unwrap();
        let start_seq = s
            .record_node_started(&t3, &NodeId::parse("a").unwrap(), &op3, 1)
            .await
            .unwrap();
        let snap = s.progress_snapshot(&t3).await.unwrap();
        assert_eq!(
            snap.starts.len(),
            1,
            "start must be present before checkpoint"
        );
        assert_eq!(
            snap.starts[0].1, start_seq,
            "start carries the allocated seq"
        );
        assert!(snap.checkpoints.is_empty(), "no checkpoint yet for t3");
    }

    #[tokio::test]
    async fn memory_node_checkpoint_roundtrips_usage_and_journals_it() {
        let s = MemoryTaskStore::new();
        let t = TaskId::parse("t-usage").unwrap();
        s.create(&rec("t-usage", 1)).await.unwrap();
        let op = OperationId::parse("op-t-usage").unwrap();
        let member = NodeId::parse("member").unwrap();
        let usage = UsageSnapshot {
            used: Some(15071),
            size: Some(258400),
            cost: None,
            terminal: None,
            at_ms: 7,
        };

        s.put_node_checkpoint_sequenced(&t, &member, &op, "OUT", true, 7, Some(&usage))
            .await
            .unwrap();
        s.put_node_checkpoint(&t, &NodeId::parse("legacy").unwrap(), "L", true, 8)
            .await
            .unwrap();

        let cps = s.node_checkpoints(&t).await.unwrap();
        let got = cps
            .iter()
            .find(|(node, ..)| node.as_str() == "member")
            .unwrap();
        assert_eq!(got.1, "OUT");
        assert!(got.2);
        assert_eq!(got.3.as_ref(), Some(&usage));
        let legacy = cps
            .iter()
            .find(|(node, ..)| node.as_str() == "legacy")
            .unwrap();
        assert!(legacy.3.is_none(), "legacy checkpoint has no usage");

        let evs = s.journal_from(&t, -1).await.unwrap();
        assert!(matches!(
            &evs[0].kind,
            OrchEventKind::NodeFinished { usage: Some(got), .. } if got == &usage
        ));
    }

    #[tokio::test]
    async fn memory_v2_checkpoint_replay_is_exact_and_trigger_commit_is_atomic() {
        let clock = Arc::new(AtomicI64::new(100));
        let s = MemoryTaskStore::with_clock({
            let clock = Arc::clone(&clock);
            Arc::new(move || clock.load(Ordering::SeqCst))
        });
        let task = TaskId::parse("task-v2-checkpoint").unwrap();
        let operation = OperationId::parse("op-task-v2-checkpoint").unwrap();
        let selected = NodeId::parse("selected").unwrap();
        s.create(&rec(task.as_str(), 1)).await.unwrap();

        let attempt = AttemptId::parse("attempt-11111111111111111111111111111111").unwrap();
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

        let start_seq = s
            .record_node_started(&task, &selected, &operation, 4)
            .await
            .unwrap();
        let checkpoint_seq = s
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
            s.put_node_checkpoint_sequenced_v2(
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
            checkpoint_seq,
            "an exact replay returns the original sequence and ignores a new observation time"
        );
        assert!(
            s.put_node_checkpoint_sequenced_v2(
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

        let mut changed_terminal = terminal.clone();
        changed_terminal.cleanup.duration_ms += 1;
        let changed_terminal_json =
            String::from_utf8(changed_terminal.encode_canonical().unwrap()).unwrap();
        assert!(
            s.put_node_checkpoint_sequenced_v2(
                &task,
                &selected,
                &operation,
                "FAILED",
                false,
                999,
                Some(&usage),
                &changed_terminal_json,
                Some(&trigger_json),
            )
            .await
            .is_err(),
            "changed terminal evidence is a conflicting replay"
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
        let independent_seq = s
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
            s.put_node_checkpoint_sequenced_v2(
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
            "a trigger-less checkpoint remains replayable after another node selected the policy"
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
        assert!(s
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
            s.get(&task).await.unwrap().unwrap().last_artifact_ms,
            Some(150),
            "a rejected trigger must not mutate task recency"
        );

        let terminals = s.node_terminal_evidence(&task).await.unwrap();
        assert_eq!(terminals.len(), 2);
        assert_eq!(terminals[0].node.as_str(), "independent");
        assert_eq!(terminals[1].node.as_str(), "selected");
        assert_eq!(
            s.workflow_task_evidence(&task)
                .await
                .unwrap()
                .policy_trigger_json
                .as_deref(),
            Some(trigger_json.as_str())
        );
        let events = s.journal_from(&task, -1).await.unwrap();
        assert_eq!(
            events.len(),
            3,
            "one start and two unique finishes are durable"
        );
        assert!(matches!(
            &events[1].kind,
            OrchEventKind::NodeFinished {
                terminal_json: Some(stored_terminal),
                policy_trigger_json: Some(stored_trigger),
                ..
            } if stored_terminal == &terminal_json && stored_trigger == &trigger_json
        ));
        assert!(s.progress_snapshot(&task).await.unwrap().starts.is_empty());
    }

    #[tokio::test]
    async fn pending_terminal_outcome_stays_hidden_until_public_projection_is_ready() {
        let store = MemoryTaskStore::new();
        let identity = crate::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        let locator = TaskAttemptLocator {
            identity: identity.clone(),
            telemetry_unavailable: None,
        };
        store
            .create_with_attempt_locator(&rec(task.as_str(), 1), &locator)
            .await
            .unwrap();
        let terminal = crate::workflow_history::AttemptTerminal {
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
            None,
            "the future terminal outcome must not outrun the public projection barrier"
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
            Some(crate::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded)
        );
    }

    #[tokio::test]
    async fn memory_journal_write() {
        let s = MemoryTaskStore::new();
        let t = TaskId::parse("task-j").unwrap();
        s.create(&rec("task-j", 1)).await.unwrap();
        let a = NodeId::parse("a").unwrap();
        let op = OperationId::parse("op-task-j").unwrap();
        let s1 = s.record_node_started(&t, &a, &op, 1).await.unwrap();
        let s2 = s
            .put_node_checkpoint_sequenced(&t, &a, &op, "oA", true, 2, None)
            .await
            .unwrap();
        let evs = s.journal_from(&t, -1).await.unwrap();
        assert_eq!(evs.len(), 2);
        assert!(matches!(evs[0].kind, OrchEventKind::NodeStarted { .. }) && evs[0].seq == s1);
        assert!(
            matches!(&evs[1].kind, OrchEventKind::NodeFinished { output, .. } if output == "oA")
                && evs[1].seq == s2
        );
        assert_eq!(evs[0].operation_id.as_str(), "op-task-j");
    }

    #[tokio::test]
    async fn create_sets_birth_flag_and_fold_inputs_consistent() {
        let s = MemoryTaskStore::new();
        let t = TaskId::parse("task-b").unwrap();
        s.create(&rec("task-b", 1)).await.unwrap();
        let a = NodeId::parse("a").unwrap();
        let op = OperationId::parse("op-task-b").unwrap();
        s.record_node_started(&t, &a, &op, 1).await.unwrap();
        s.put_node_checkpoint_sequenced(&t, &a, &op, "oA", true, 2, None)
            .await
            .unwrap();

        let fi = s.journal_fold_inputs(&t).await.unwrap();
        assert!(fi.complete_from_birth);
        assert_eq!(fi.events.len(), 2);
        assert_eq!(fi.scalars.cut_seq, 2);
    }

    #[tokio::test]
    async fn memory_turn_log_row_lookup() {
        let store = MemoryTaskStore::new();
        write_finished_turn(
            &store,
            "turn-a",
            "ctx-a",
            Some("task-a"),
            20,
            2,
            4,
            Some(("USD", 0.25)),
        )
        .await;

        let found = store
            .turn_log_row(&TurnId::parse("turn-a").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.turn_id.as_str(), "turn-a");
        assert_eq!(found.task_id.as_ref().unwrap().as_str(), "task-a");
        assert_eq!(
            found.traceparent.unwrap().to_header_value(),
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        );

        assert!(store
            .turn_log_row(&TurnId::parse("missing").unwrap())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn memory_turn_log_rows_for_task_orders_and_limits() {
        let store = MemoryTaskStore::new();
        write_finished_turn(&store, "turn-c", "ctx-a", Some("task-a"), 30, 1, 1, None).await;
        write_finished_turn(&store, "turn-a", "ctx-a", Some("task-a"), 10, 1, 1, None).await;
        write_finished_turn(&store, "turn-b", "ctx-a", Some("task-a"), 20, 1, 1, None).await;
        write_finished_turn(&store, "turn-x", "ctx-a", Some("task-x"), 5, 1, 1, None).await;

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
    async fn memory_turn_log_usage_for_task_is_unbounded_and_single_currency() {
        let store = MemoryTaskStore::new();
        write_finished_turn(
            &store,
            "turn-1",
            "ctx-a",
            Some("task-a"),
            10,
            2,
            3,
            Some(("USD", 0.10)),
        )
        .await;
        write_finished_turn(
            &store,
            "turn-2",
            "ctx-a",
            Some("task-a"),
            20,
            5,
            7,
            Some(("USD", 0.20)),
        )
        .await;
        write_finished_turn(
            &store,
            "turn-3",
            "ctx-a",
            Some("task-a"),
            30,
            11,
            13,
            Some(("USD", 0.30)),
        )
        .await;

        let agg = store
            .turn_log_usage_for_task(&TaskId::parse("task-a").unwrap())
            .await
            .unwrap()
            .unwrap();
        let cost = agg.cost.as_ref().cloned().unwrap_or(UsageCost {
            amount: 0.0,
            currency: String::new(),
        });

        assert_eq!(agg.rows, 3);
        assert_eq!(agg.input_tokens, Some(18));
        assert_eq!(agg.output_tokens, Some(23));
        assert_eq!(agg.thought_tokens, Some(9));
        assert_eq!(agg.cached_read_tokens, None);
        assert_eq!(agg.cached_write_tokens, Some(15));
        assert_eq!(cost.currency, "USD");
        assert!((cost.amount - 0.60).abs() < 0.000_001);
        assert_eq!(agg.at_ms, 30);
    }

    #[tokio::test]
    async fn memory_turn_log_usage_for_task_omits_mixed_currency_cost() {
        let store = MemoryTaskStore::new();
        write_finished_turn(
            &store,
            "turn-1",
            "ctx-a",
            Some("task-a"),
            10,
            2,
            3,
            Some(("USD", 0.10)),
        )
        .await;
        write_finished_turn(
            &store,
            "turn-2",
            "ctx-a",
            Some("task-a"),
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
    async fn memory_latest_turn_log_row_for_session_returns_latest() {
        let store = MemoryTaskStore::new();
        write_finished_turn(&store, "turn-old", "ctx-a", None, 10, 1, 1, None).await;
        write_finished_turn(&store, "turn-new", "ctx-a", None, 20, 1, 1, None).await;
        write_finished_turn(&store, "turn-other", "ctx-b", None, 30, 1, 1, None).await;

        let row = store
            .latest_turn_log_row_for_session(&ContextId::parse("ctx-a").unwrap())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(row.turn_id.as_str(), "turn-new");
    }

    #[tokio::test]
    async fn memory_journal_jsonl_bounded_body_counts_and_limits() {
        let store = MemoryTaskStore::new();
        let task = TaskId::parse("task-a").unwrap();
        let op = OperationId::parse("op-a").unwrap();
        store.create(&rec("task-a", 1)).await.unwrap();
        store
            .record_event_sequenced(
                &task,
                &op,
                10,
                OrchEventKind::Progress {
                    progress: crate::orch::ProgressPayload::legacy("one"),
                },
            )
            .await
            .unwrap();
        store
            .record_event_sequenced(
                &task,
                &op,
                11,
                OrchEventKind::Progress {
                    progress: crate::orch::ProgressPayload::legacy("two"),
                },
            )
            .await
            .unwrap();

        let body = store
            .journal_jsonl_bounded(&task, 10, 10_000)
            .await
            .unwrap();

        match body {
            JournalRead::Body {
                jsonl,
                events,
                bytes,
            } => {
                assert_eq!(events, 2);
                assert_eq!(bytes as usize, jsonl.len());
                assert_eq!(jsonl.lines().count(), 2);
                assert!(jsonl.ends_with('\n'));
            }
            JournalRead::TooLarge { .. } => panic!("journal should fit"),
        }

        assert!(matches!(
            store.journal_jsonl_bounded(&task, 1, 10_000).await.unwrap(),
            JournalRead::TooLarge { events: 2, .. }
        ));
        assert!(matches!(
            store.journal_jsonl_bounded(&task, 10, 1).await.unwrap(),
            JournalRead::TooLarge { events: 2, .. }
        ));
    }

    #[tokio::test]
    async fn memory_node_checkpoint_nodes_and_output_are_bounded() {
        let store = MemoryTaskStore::new();
        let task = TaskId::parse("task-a").unwrap();
        store.create(&rec("task-a", 1)).await.unwrap();
        store
            .put_node_checkpoint(
                &task,
                &NodeId::parse("node-b").unwrap(),
                "large-output",
                true,
                10,
            )
            .await
            .unwrap();
        store
            .put_node_checkpoint(&task, &NodeId::parse("node-a").unwrap(), "small", false, 11)
            .await
            .unwrap();

        let nodes = store.node_checkpoint_nodes(&task).await.unwrap();
        assert_eq!(
            nodes.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
            vec!["node-b", "node-a"]
        );

        let output = store
            .node_checkpoint_output(&task, &NodeId::parse("node-a").unwrap(), 10)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            output,
            NodeCheckpointOutput::Found {
                output: "small".into(),
                ok: false,
                usage: None,
                bytes: 5
            }
        );

        assert_eq!(
            store
                .node_checkpoint_output(&task, &NodeId::parse("node-b").unwrap(), 3)
                .await
                .unwrap(),
            Some(NodeCheckpointOutput::TooLarge { bytes: 12 })
        );
    }

    #[tokio::test]
    async fn atomic_primary_admission_rejects_completed_cross_execution_attempt_reuse() {
        let store = MemoryTaskStore::new();
        let first_identity = crate::ids::AttemptIdentity::initial().unwrap();
        let first_task = TaskId::parse(first_identity.execution_id.as_str()).unwrap();
        let first_locator = TaskAttemptLocator {
            identity: first_identity.clone(),
            telemetry_unavailable: None,
        };
        store
            .create_with_attempt_locator(&rec(first_task.as_str(), 1), &first_locator)
            .await
            .unwrap();
        store
            .set_terminal(
                &first_task,
                TaskRecordStatus::Completed,
                Some("done"),
                None,
                2,
            )
            .await
            .unwrap();

        let mut colliding_identity = crate::ids::AttemptIdentity::initial().unwrap();
        let colliding_task = TaskId::parse(colliding_identity.execution_id.as_str()).unwrap();
        colliding_identity.attempt_id = first_identity.attempt_id;
        let colliding_locator = TaskAttemptLocator {
            identity: colliding_identity,
            telemetry_unavailable: None,
        };
        assert!(store
            .create_with_attempt_locator(&rec(colliding_task.as_str(), 3), &colliding_locator,)
            .await
            .is_err());
        assert_eq!(store.get(&colliding_task).await.unwrap(), None);
        assert_eq!(
            store.get_attempt_locator(&colliding_task).await.unwrap(),
            None,
            "a global collision cannot leave a task or locator partially visible"
        );
        assert_eq!(
            store.get_attempt_locator(&first_task).await.unwrap(),
            Some(first_locator)
        );
    }

    #[tokio::test]
    async fn concurrent_primary_attempt_collision_has_exactly_one_atomic_winner() {
        let store = Arc::new(MemoryTaskStore::new());
        let first_identity = crate::ids::AttemptIdentity::initial().unwrap();
        let mut second_identity = crate::ids::AttemptIdentity::initial().unwrap();
        second_identity.attempt_id = first_identity.attempt_id.clone();
        let first_task = TaskId::parse(first_identity.execution_id.as_str()).unwrap();
        let second_task = TaskId::parse(second_identity.execution_id.as_str()).unwrap();
        let first_record = rec(first_task.as_str(), 1);
        let second_record = rec(second_task.as_str(), 1);
        let first_locator = TaskAttemptLocator {
            identity: first_identity,
            telemetry_unavailable: None,
        };
        let second_locator = TaskAttemptLocator {
            identity: second_identity,
            telemetry_unavailable: None,
        };

        let first_store = store.clone();
        let second_store = store.clone();
        let (first, second) = tokio::join!(
            async move {
                first_store
                    .create_with_attempt_locator(&first_record, &first_locator)
                    .await
            },
            async move {
                second_store
                    .create_with_attempt_locator(&second_record, &second_locator)
                    .await
            }
        );
        assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
        let rows = store.list(10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(store
            .get_attempt_locator(&rows[0].id)
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn attempt_locator_is_create_only_task_bound_and_atomically_advanced() {
        let store = MemoryTaskStore::new();
        let first_identity = crate::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(first_identity.execution_id.as_str()).unwrap();
        store.create(&rec(task.as_str(), 1)).await.unwrap();
        let first = TaskAttemptLocator {
            identity: first_identity.clone(),
            telemetry_unavailable: None,
        };

        let unrelated = TaskAttemptLocator {
            identity: crate::ids::AttemptIdentity::initial().unwrap(),
            telemetry_unavailable: None,
        };
        assert!(store.put_attempt_locator(&task, &unrelated).await.is_err());
        store.put_attempt_locator(&task, &first).await.unwrap();
        assert!(
            store.put_attempt_locator(&task, &first).await.is_err(),
            "initial locator insertion is create-only"
        );

        let next = TaskAttemptLocator {
            identity: first_identity.resume().unwrap(),
            telemetry_unavailable: None,
        };
        let mut forged = next.clone();
        forged.identity.parent_attempt_id = None;
        assert!(store
            .claim_resume_attempt_with_locator(&task, 3, 2, &first, &forged)
            .await
            .is_err());
        assert_eq!(
            store.get_attempt_locator(&task).await.unwrap(),
            Some(first.clone())
        );
        assert_eq!(store.get(&task).await.unwrap().unwrap().resume_attempts, 0);

        assert_eq!(
            store
                .claim_resume_attempt_with_locator(&task, 3, 2, &first, &next)
                .await
                .unwrap(),
            ResumeClaim::Resumable { attempt: 1 }
        );
        assert_eq!(
            store.get_attempt_locator(&task).await.unwrap(),
            Some(next.clone())
        );
        assert_eq!(store.get(&task).await.unwrap().unwrap().resume_attempts, 1);
    }

    #[tokio::test]
    async fn telemetry_marker_and_resume_cas_are_scoped_to_the_current_attempt() {
        let store = MemoryTaskStore::new();
        let first_identity = crate::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(first_identity.execution_id.as_str()).unwrap();
        store.create(&rec(task.as_str(), 1)).await.unwrap();
        let first = TaskAttemptLocator {
            identity: first_identity.clone(),
            telemetry_unavailable: None,
        };
        let next = TaskAttemptLocator {
            identity: first_identity.resume().unwrap(),
            telemetry_unavailable: None,
        };
        store.put_attempt_locator(&task, &first).await.unwrap();
        store
            .claim_resume_attempt_with_locator(&task, 1, 2, &first, &next)
            .await
            .unwrap();

        assert!(store
            .mark_attempt_telemetry_unavailable(
                &task,
                &first.identity.attempt_id,
                crate::workflow_history::LedgerUnavailableReason::Io,
            )
            .await
            .is_err());
        store
            .mark_attempt_telemetry_unavailable(
                &task,
                &next.identity.attempt_id,
                crate::workflow_history::LedgerUnavailableReason::Io,
            )
            .await
            .unwrap();
        let current = store.get_attempt_locator(&task).await.unwrap().unwrap();
        assert_eq!(
            current.telemetry_unavailable,
            Some(crate::workflow_history::LedgerUnavailableReason::Io)
        );

        let third = TaskAttemptLocator {
            identity: next.identity.resume().unwrap(),
            telemetry_unavailable: None,
        };
        assert!(store
            .claim_resume_attempt_with_locator(&task, 2, 3, &first, &third)
            .await
            .is_err());
        assert_eq!(
            store
                .claim_resume_attempt_with_locator(&task, 1, 3, &current, &third)
                .await
                .unwrap(),
            ResumeClaim::Exhausted
        );
        assert_eq!(
            store.get_attempt_locator(&task).await.unwrap(),
            Some(current)
        );
    }

    #[tokio::test]
    async fn v3_task_rows_are_attempt_scoped_and_replay_their_own_sequences() {
        use crate::execution_policy::{
            NodeCleanupRecordV2, NodeCleanupV2, NodePrimaryDispositionV1, NodePrimaryRecordV3,
            Sha256HexV1, WorktreePreservationDispositionV1, WorktreePreservationResultV1,
        };
        use crate::workflow_history::{
            AttemptReservation, AttemptReservationV3, HistoryNodeReservationV3,
            WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
        };

        let store = MemoryTaskStore::new();
        let task = TaskId::parse("task-v3").unwrap();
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

        let reservation = |attempt: &str, flight: char| {
            let controls = crate::execution_policy::resolve_execution_policy_v1(
                &crate::execution_policy::WorkflowControlDefaultsV1::default(),
                &crate::execution_policy::ExecutionPolicyInvocationV1::default(),
                false,
                crate::execution_policy::PolicyActivationV1::Production,
            )
            .unwrap();
            let controls_json = String::from_utf8(controls.encode_canonical().unwrap()).unwrap();
            AttemptReservationV3 {
                schema_version: WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
                reservation: AttemptReservation {
                    identity: crate::ids::AttemptIdentity {
                        execution_id: crate::ids::ExecutionId::parse(
                            "exec-33333333333333333333333333333333",
                        )
                        .unwrap(),
                        attempt_id: AttemptId::parse(attempt).unwrap(),
                        ordinal: 0,
                        parent_attempt_id: None,
                    },
                    task_id: Some(task.clone()),
                    workflow: "review".into(),
                    task_class: "workflow".into(),
                    surface: crate::workflow_history::ExecutionSurface::Offline,
                    policy: "r2f1b".into(),
                    workload_fingerprint: "shape".into(),
                    started_ms: 1,
                    workload_fingerprint_complete: true,
                    prompt_acceptance: "not_dispatched".into(),
                    pinned: false,
                },
                controls_fingerprint: format!(
                    "controls-{}",
                    Sha256HexV1::digest(controls_json.as_bytes()).as_str()
                ),
                workflow_snapshot_digest: Sha256HexV1::digest(b"task-store-v3-snapshot"),
                expected_node_count: 1,
                nodes: vec![HistoryNodeReservationV3 {
                    node: NodeId::parse("root").unwrap(),
                    sorted_ordinal: 0,
                    resource_flight_id: crate::resource_flight::ResourceFlightIdV1::parse(format!(
                        "resource-flight-{}",
                        flight.to_string().repeat(64)
                    ))
                    .unwrap(),
                }],
                controls_json,
            }
        };

        let attempt1 = AttemptId::parse("attempt-31313131313131313131313131313131").unwrap();
        let attempt2 = AttemptId::parse("attempt-32323232323232323232323232323232").unwrap();
        let row1 = reservation(attempt1.as_str(), 'a');
        let row2 = reservation(attempt2.as_str(), 'b');
        let node = NodeId::parse("root").unwrap();
        let op = OperationId::parse("op-v3").unwrap();
        store
            .reserve_node_terminal_rows_v3(&task, &attempt1, &row1)
            .await
            .unwrap();
        let primary = NodePrimaryRecordV3 {
            schema_version: crate::execution_policy::NODE_PRIMARY_RECORD_SCHEMA_V3,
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
        assert!(store
            .put_node_primary_sequenced_v3(
                &TaskId::parse("other-task").unwrap(),
                &attempt1,
                &node,
                &op,
                4,
                &primary_json,
            )
            .await
            .is_err());
        assert!(store
            .put_node_primary_sequenced_v3(
                &task,
                &AttemptId::parse("attempt-33333333333333333333333333333333").unwrap(),
                &node,
                &op,
                5,
                &primary_json,
            )
            .await
            .is_err());

        let cleanup = NodeCleanupRecordV2 {
            schema_version: crate::execution_policy::NODE_CLEANUP_RECORD_SCHEMA_V2,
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
            .settle_node_cleanup_sequenced_v3(&task, &attempt1, &node, &op, 6, &cleanup_json)
            .await
            .unwrap();
        assert!(cleanup_seq > seq2);
        assert_eq!(
            store
                .settle_node_cleanup_sequenced_v3(&task, &attempt1, &node, &op, 7, &cleanup_json,)
                .await
                .unwrap(),
            cleanup_seq
        );
        let mut changed_cleanup = cleanup.clone();
        changed_cleanup.cleanup = NodeCleanupV2::Complete { duration_ms: 2 };
        let changed_json = String::from_utf8(changed_cleanup.encode_canonical().unwrap()).unwrap();
        assert!(store
            .settle_node_cleanup_sequenced_v3(&task, &attempt1, &node, &op, 8, &changed_json,)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn session_cwd_roundtrip() {
        // A TaskRecord with session_cwd=Some("/req") must survive create→get intact.
        let s = MemoryTaskStore::new();
        let id = TaskId::parse("cwd-1").unwrap();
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
            "session_cwd must survive create→get"
        );
    }
}
