//! WorkflowExecutor — runs a validated DAG over the registry. Each node: configure_session
//! → prompt → concatenate Update::Text into the node output. Cancel via token.
use crate::accounting::WorkflowAccountingInvocationV1;
use crate::cancellation_settlement as cs;
use crate::fanout::{
    classify_offline_barrier_error_v1, FanOutControllerV1, PolicyActionV1,
    PolicyTriggerBarrierResultV1, ReadyNodeTerminalV1,
};
use crate::graph::{WorkflowGraph, WorkflowNode};
use crate::run_spec::WorkflowRunSpecV1;
use crate::scheduler_arbitration as sa;
use crate::template::render;
use bridge_core::attempt_activity::{
    ActivityKind, ActivityReason, AttemptActivity, AttemptPhase, AttemptScheduleV1,
};
use bridge_core::attestation::{
    append_prompt_contract, prefix_attestation_request_for_capability, HarvestSanitizationMode,
    PrefixAttestationCapability, PrefixAttestationStatus,
};
use bridge_core::domain::{AgentEntry, AgentOverride, EffectiveConfig, Part, SessionSpec};
use bridge_core::error::BridgeError;
use bridge_core::execution_policy as ep;
use bridge_core::execution_policy::{
    freeze_provider_attempt_v1, BoundProviderEffectV1, BoundSessionSpecV1, DependencySetRefV1,
    FrozenNodeExecutionIdentityV1, FrozenProviderLogicalSessionV1, LedgerAdmissionV1, NodeCauseV1,
    NodeCleanupDispositionV1, NodeCleanupV1, NodePrimaryDispositionV1, NodeTerminalV1,
    PolicyNodeRefV1, PolicyTriggerV1, ProviderEffectKeyV1, ProviderFreezeInputV1, Sha256HexV1,
    SynthesisModeV1, EXECUTION_POLICY_SCHEMA_V1,
};
use bridge_core::fallback_runtime::FrozenFallbackInvocationV1;
use bridge_core::fixed_grace_timer::FixedGraceTimerV1;
use bridge_core::harvest::{
    commit_harvested_completion, CompletionBodyOrigin, HarvestAuditStore, NoopHarvestAuditStore,
};
use bridge_core::ids::{AgentId, ContextId, NodeId, OperationId, SessionId};
use bridge_core::mechanical_impossibility as mi;
use bridge_core::no_progress_warning::{NoProgressWarningEpochV1, NO_PROGRESS_WARNING_INTERVAL_MS};
use bridge_core::orch::UsageSnapshot;
use bridge_core::permission::TurnMeta;
use bridge_core::ports::{
    classify_failure, AgentBackend, AgentRegistry, BackendCleanupDispositionV1, BackendObservers,
    BoundEntryUseV1, CheckoutPreservationReasonV1, CheckoutPreservationV1, CheckoutSettlementV1,
    DiagnosticObserver, DiagnosticObserverFactory, FailureClass, ObsEvent, Observer, Resolved,
    RichEventSinkFactory, TurnContext, TurnOutcome, Update, UsageFinalization,
    WorkflowCheckoutOutcomeV1, STOP_REASON_CANCELLED,
};
use bridge_core::resource_flight::BoundedRecoveryReasonV1;
use bridge_core::retained_resource_flight::CleanupDeadlineTransferV1;
use bridge_core::routing::FallbackCandidateV1;
use bridge_core::task_store::{CandidateOutputV1, CandidateProgressV1, TaskStore};
use bridge_core::translator::{AccountingFailureV1, PreparedAccountingTurnV1};
use bridge_core::turn_liveness::{TurnLivenessRequestV1, TurnLivenessValueV1};
use bridge_core::SessionCwd;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
/// A deterministic, test-only fault injected after a checkout has been recorded.
///
/// Canonical policy serialization and terminal accounting are infallible for valid public inputs,
/// so these probes exercise the executor's otherwise defensive post-recording error exits.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PostRecordingExitFaultForTest {
    PolicyFinalize,
    Encode,
    Invariant,
    SchedulerArmed(bool),
    AcknowledgementExternalCancel(bool),
}

#[cfg(test)]
fn inject_acknowledgement_external_cancel_for_test(
    ctx: &WorkflowRunContext,
    cancel: &CancellationToken,
) {
    if matches!(
        ctx.post_recording_exit_fault,
        Some(PostRecordingExitFaultForTest::AcknowledgementExternalCancel(_))
    ) {
        cancel.cancel();
    }
}

/// Per-request context forwarded opaquely through the executor to each node's
/// `configure_session` call. The scheduler/topo logic MUST NOT read this — it
/// is only consumed at the `SessionSpec` build site in `run_node`.
#[derive(Clone)]
pub struct WorkflowRunContext {
    pub session_cwd: Option<SessionCwd>,
    pub make_rich_sink: Option<Arc<dyn RichEventSinkFactory>>,
    pub observer: Arc<dyn Observer>,
    pub parent_traceparent: Option<bridge_core::ports::TraceParent>,
    pub task_id: Option<bridge_core::ids::TaskId>,
    pub prompt_id: Option<String>,
    pub harvest_audit_store: Arc<dyn HarvestAuditStore>,
    /// Heartbeat board key for every node turn of this run: the local `run-workflow`'s
    /// execution id (not its attempt id), or the served task id. Never persisted; `None`
    /// registers no turn.
    pub observer_key: Option<String>,
    #[cfg(test)]
    post_recording_exit_fault: Option<PostRecordingExitFaultForTest>,
}

impl Default for WorkflowRunContext {
    fn default() -> Self {
        Self {
            session_cwd: None,
            make_rich_sink: None,
            observer: Arc::new(bridge_observ::NoopObserver),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
            #[cfg(test)]
            post_recording_exit_fault: None,
        }
    }
}

/// An optional, fail-open telemetry barrier polled immediately before the
/// provider prompt future. Callers absorb persistence failures inside the
/// callback so workflow telemetry can never cancel the primary workload.
pub type PromptDispatchBarrier =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Exact canonical checkpoint payload selected by the fan-out controller.
/// The callback must resolve one closed barrier result before policy action.
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyTriggerCheckpointV1 {
    pub node: NodeId,
    pub output: String,
    pub ok: bool,
    pub usage: Option<UsageSnapshot>,
    pub terminal_json: String,
    pub policy_trigger_json: String,
}

pub type PolicyTriggerBarrier = Arc<
    dyn Fn(
            PolicyTriggerCheckpointV1,
        ) -> Pin<Box<dyn Future<Output = PolicyTriggerBarrierResultV1> + Send>>
        + Send
        + Sync,
>;
type BarrierFut = futures::future::BoxFuture<'static, PolicyTriggerBarrierResultV1>;

async fn reach_policy_trigger_barrier_v1(
    admission: &LedgerAdmissionV1,
    barrier: Option<&PolicyTriggerBarrier>,
    checkpoint: PolicyTriggerCheckpointV1,
) -> PolicyTriggerBarrierResultV1 {
    match admission {
        LedgerAdmissionV1::HistoryLedgerUnavailable { reason } => {
            classify_offline_barrier_error_v1((*reason).into())
        }
        LedgerAdmissionV1::DurablePrimaryTaskStore => {
            let Some(barrier) = barrier else {
                return PolicyTriggerBarrierResultV1::PrimaryFailed;
            };
            match barrier(checkpoint).await {
                PolicyTriggerBarrierResultV1::ServedPrimaryCommitted => {
                    PolicyTriggerBarrierResultV1::ServedPrimaryCommitted
                }
                PolicyTriggerBarrierResultV1::PrimaryFailed
                | PolicyTriggerBarrierResultV1::OfflineHistoryCommitted
                | PolicyTriggerBarrierResultV1::OfflineTelemetryUnavailable { .. } => {
                    PolicyTriggerBarrierResultV1::PrimaryFailed
                }
            }
        }
        LedgerAdmissionV1::HistoryLedgerAdmitted { .. } => {
            let Some(barrier) = barrier else {
                return PolicyTriggerBarrierResultV1::PrimaryFailed;
            };
            match barrier(checkpoint).await {
                PolicyTriggerBarrierResultV1::OfflineHistoryCommitted => {
                    PolicyTriggerBarrierResultV1::OfflineHistoryCommitted
                }
                PolicyTriggerBarrierResultV1::OfflineTelemetryUnavailable { reason }
                    if reason
                        != bridge_core::workflow_history::LedgerUnavailableReason::Collision =>
                {
                    PolicyTriggerBarrierResultV1::OfflineTelemetryUnavailable { reason }
                }
                PolicyTriggerBarrierResultV1::PrimaryFailed
                | PolicyTriggerBarrierResultV1::ServedPrimaryCommitted
                | PolicyTriggerBarrierResultV1::OfflineTelemetryUnavailable { .. } => {
                    PolicyTriggerBarrierResultV1::PrimaryFailed
                }
            }
        }
    }
}

fn canonical_terminal_json_v1(terminal: &NodeTerminalV1) -> Result<String, BridgeError> {
    String::from_utf8(
        terminal
            .encode_canonical()
            .map_err(|_| BridgeError::InvalidStateTransition)?,
    )
    .map_err(|_| BridgeError::InvalidStateTransition)
}

fn terminal_completed_v1(terminal: &NodeTerminalV1) -> bool {
    terminal.primary == NodePrimaryDispositionV1::Completed
}

fn degraded_input_text_v1(
    legacy_output: &str,
    terminal: Option<&NodeTerminalV1>,
) -> Result<(String, bool), BridgeError> {
    let Some(terminal) = terminal else {
        return Ok((legacy_output.to_owned(), false));
    };
    if terminal_completed_v1(terminal) {
        return Ok((legacy_output.to_owned(), terminal.degraded_ancestry));
    }
    let terminal_json = canonical_terminal_json_v1(terminal)?;
    Ok((
        format!("{{\"type\":\"a2a_bridge.node_failure.v1\",\"terminal\":{terminal_json}}}"),
        true,
    ))
}

fn disposition_from_terminal_v1(terminal: &NodeTerminalV1) -> NodeDisposition {
    match terminal.primary {
        NodePrimaryDispositionV1::Completed if terminal.degraded_ancestry => {
            NodeDisposition::CompletedDegraded
        }
        NodePrimaryDispositionV1::Completed => NodeDisposition::Completed,
        NodePrimaryDispositionV1::CanceledWorkflow
        | NodePrimaryDispositionV1::CanceledPolicy
        | NodePrimaryDispositionV1::CanceledNode => NodeDisposition::Canceled,
        NodePrimaryDispositionV1::SkippedDependency => NodeDisposition::SkippedDependency,
        NodePrimaryDispositionV1::NotStartedPolicy => NodeDisposition::NotStartedPolicy,
        NodePrimaryDispositionV1::Failed
        | NodePrimaryDispositionV1::TimedOut
        | NodePrimaryDispositionV1::InterruptedLegacy
        | NodePrimaryDispositionV1::Deadline => NodeDisposition::Failed,
    }
}

fn is_timeout_error(error: &BridgeError) -> bool {
    match error {
        BridgeError::AgentTimedOut | BridgeError::CancelTimeout => true,
        BridgeError::AgentFailure { diagnostic } => {
            diagnostic.class() == bridge_core::diagnostics::DiagnosticFailureClass::Timeout
        }
        _ => false,
    }
}

fn prompt_acceptance_for_terminal(error: Option<&BridgeError>) -> bool {
    match error {
        Some(BridgeError::AgentFailure { diagnostic }) => {
            diagnostic.prompt_may_have_been_accepted()
        }
        _ => false,
    }
}

fn canonical_trigger_json_v1(
    trigger: &bridge_core::execution_policy::PolicyTriggerV1,
) -> Result<String, BridgeError> {
    String::from_utf8(
        trigger
            .encode_canonical()
            .map_err(|_| BridgeError::InvalidStateTransition)?,
    )
    .map_err(|_| BridgeError::InvalidStateTransition)
}

/// Additive diagnostic-authority wrapper for workflow execution. Keeping the
/// factory out of [`WorkflowRunContext`] preserves source compatibility for
/// downstream exhaustive struct literals while making durable authority an
/// explicit choice at the executor entrypoint.
#[derive(Clone)]
pub struct WorkflowDiagnosticContext {
    request: WorkflowRunContext,
    factory: Arc<dyn DiagnosticObserverFactory>,
    prompt_dispatch: Option<PromptDispatchBarrier>,
    policy_trigger: Option<PolicyTriggerBarrier>,
    frozen_authority: Option<FrozenWorkflowAuthority>,
    accounting: Option<WorkflowAccountingInvocationV1>,
}

#[derive(Clone)]
struct FrozenWorkflowAuthority {
    run_spec: Arc<WorkflowRunSpecV1>,
    provider_effect_key: Option<Arc<ProviderEffectKeyV1>>,
    /// The admitted R2f1b contract. `None` on every V2 route — and on every production route,
    /// because nothing production-side constructs one (slice-2 brief §5.2).
    r2f1b: Option<Arc<crate::admission::R2f1bAdmissionV1>>,
}

impl FrozenWorkflowAuthority {
    fn node_identity(
        &self,
        node: &WorkflowNode,
    ) -> Result<&FrozenNodeExecutionIdentityV1, BridgeError> {
        let node_digest = Sha256HexV1::digest(node.id.as_str().as_bytes());
        let identity = self
            .run_spec
            .node_execution_identities
            .iter()
            .find(|identity| identity.node.id_sha256 == node_digest)
            .ok_or(BridgeError::ConfigMismatch {
                field: "node_execution_identity",
            })?;
        if identity.selection.agent != node.agent {
            return Err(BridgeError::ConfigMismatch {
                field: "provider_selection",
            });
        }
        Ok(identity)
    }
}

/// True when at least one node explicitly renders the run-workflow input variable.
pub fn graph_consumes_input(graph: &WorkflowGraph) -> bool {
    graph
        .nodes
        .iter()
        .any(|node| node.prompt_template.contains("{{input}}"))
}

/// Error text for the local CLI guard that prevents a non-empty `--input` brief
/// from being silently ignored by a workflow whose prompts never reference it.
pub fn input_consumption_error(graph: &WorkflowGraph, input: &str) -> Option<String> {
    if input.is_empty() || graph_consumes_input(graph) {
        None
    } else {
        Some(format!(
            "workflow {:?} has no node prompt containing {{{{input}}}}, so the supplied --input would be ignored",
            graph.id.as_str()
        ))
    }
}

impl WorkflowDiagnosticContext {
    pub fn new(request: WorkflowRunContext, factory: Arc<dyn DiagnosticObserverFactory>) -> Self {
        Self {
            request,
            factory,
            prompt_dispatch: None,
            policy_trigger: None,
            frozen_authority: None,
            accounting: None,
        }
    }

    /// Opt this invocation into durable prompt accounting, independent of telemetry.
    pub fn with_accounting(mut self, invocation: WorkflowAccountingInvocationV1) -> Self {
        self.accounting = Some(invocation);
        self
    }

    pub fn with_prompt_dispatch_barrier(mut self, barrier: PromptDispatchBarrier) -> Self {
        self.prompt_dispatch = Some(barrier);
        self
    }

    pub fn with_policy_trigger_barrier(mut self, barrier: PolicyTriggerBarrier) -> Self {
        self.policy_trigger = Some(barrier);
        self
    }

    /// Bind this invocation to a COMPLETE admission result — spec, key, and the admitted R2f1b
    /// contract if there is one.
    ///
    /// **This is the constructor every production authority consumer must use.** Taking the
    /// admission result apart field by field is what made `AdmittedWorkflowRunV1::r2f1b`
    /// write-only in production (slice 2b2 repair R1): both consumers passed `run_spec` and
    /// `provider_effect_key` to [`Self::with_frozen_run_spec`], which hardcodes `r2f1b: None`, so
    /// an admitted `ManualOnlyR2f1a` contract was silently dropped and the run degraded to V2 —
    /// legacy `add`, `.meta.json`, no custody record — with nothing failing.
    ///
    /// Consuming the whole value makes that class of drop a compile error rather than a silent
    /// downgrade: a future field added to `AdmittedWorkflowRunV1` has exactly one place to be
    /// wired, and the ordering obligation ([`Self::with_frozen_r2f1b_contract`] needs the spec
    /// first) is discharged here once instead of at every call site.
    pub fn with_admitted_workflow_run(
        self,
        admitted: crate::admission::AdmittedWorkflowRunV1,
        // Destructured rather than dotted, so adding a field to the admission result breaks this
        // function until someone decides what it means.
    ) -> Result<Self, BridgeError> {
        let crate::admission::AdmittedWorkflowRunV1 {
            run_spec,
            provider_effect_key,
            r2f1b,
            fresh_r2f1b_admission,
        } = admitted;
        let context = self.with_frozen_run_spec(run_spec, provider_effect_key)?;
        match (r2f1b, fresh_r2f1b_admission) {
            (None, None) => Ok(context),
            (None, Some(_)) => Err(BridgeError::ConfigInvalid {
                reason: "fresh R2f1b admission proof without its admitted contract".into(),
            }),
            (Some(r2f1b), fresh_r2f1b_admission) => {
                context.with_admitted_r2f1b_contract(r2f1b, fresh_r2f1b_admission)
            }
        }
    }

    /// Bind this invocation to one validated V2 run specification and its separately held
    /// provider-effect commitment key. The key is never persisted by the workflow layer.
    ///
    /// Prefer [`Self::with_admitted_workflow_run`] when you hold a whole
    /// [`crate::admission::AdmittedWorkflowRunV1`]: this entry hardcodes `r2f1b: None`, so calling
    /// it with an admission result's fields silently drops an admitted contract.
    pub fn with_frozen_run_spec(
        mut self,
        run_spec: Arc<WorkflowRunSpecV1>,
        provider_effect_key: Option<Arc<ProviderEffectKeyV1>>,
    ) -> Result<Self, BridgeError> {
        run_spec
            .validate()
            .map_err(|error| BridgeError::ConfigInvalid {
                reason: format!("invalid frozen workflow run specification: {error}"),
            })?;
        if self.request.session_cwd != run_spec.requested_session_cwd {
            return Err(BridgeError::ConfigMismatch {
                field: "requested_session_cwd",
            });
        }
        for identity in &run_spec.node_execution_identities {
            for attempt in &identity.provider_attempts {
                if let Some(expected) = &attempt.effect.secret_commitment_key_id {
                    let Some(actual) = provider_effect_key.as_ref().map(|key| key.key_id()) else {
                        return Err(BridgeError::ConfigInvalid {
                            reason: "frozen provider effect requires its commitment key".into(),
                        });
                    };
                    if &actual != expected {
                        return Err(BridgeError::ConfigMismatch {
                            field: "provider_effect_key_id",
                        });
                    }
                }
            }
        }
        self.frozen_authority = Some(FrozenWorkflowAuthority {
            run_spec,
            provider_effect_key,
            r2f1b: None,
        });
        Ok(self)
    }

    /// Bind this invocation to one admitted R2f1b contract, making the run V3.
    ///
    /// Requires [`Self::with_frozen_run_spec`] first: the contract's custody plans are matched
    /// against the delivery spec's frozen checkouts, so binding one without the other would
    /// accept a contract nothing checks it against. The activation refusal is re-applied here
    /// rather than trusted from admission, because this is a second boundary a caller can reach
    /// (it is `pub`), and a rule enforced at one of two entrances is not enforced.
    pub fn with_frozen_r2f1b_contract(
        self,
        r2f1b: Arc<crate::admission::R2f1bAdmissionV1>,
    ) -> Result<Self, BridgeError> {
        self.with_admitted_r2f1b_contract(r2f1b, None)
    }

    fn with_admitted_r2f1b_contract(
        mut self,
        r2f1b: Arc<crate::admission::R2f1bAdmissionV1>,
        fresh_r2f1b_admission: Option<Arc<crate::admission::FreshR2f1bAdmissionProofV1>>,
    ) -> Result<Self, BridgeError> {
        let authority =
            self.frozen_authority
                .as_mut()
                .ok_or_else(|| BridgeError::ConfigInvalid {
                    reason: "an R2f1b contract needs its frozen run specification first".into(),
                })?;
        if let Some(proof) = fresh_r2f1b_admission {
            if !proof.admits_run_spec(&authority.run_spec) {
                return Err(BridgeError::ConfigInvalid {
                    reason:
                        "fresh R2f1b admission proof does not match the admitted run specification"
                            .into(),
                });
            }
            if !proof.admits_contract(&r2f1b) {
                return Err(BridgeError::ConfigInvalid {
                    reason: "fresh R2f1b admission proof does not match the admitted contract"
                        .into(),
                });
            }
            crate::admission::admit_fresh_r2f1b_contract_v1(
                &authority.run_spec.attempt_id,
                &r2f1b,
            )?;
        } else {
            crate::admission::admit_r2f1b_contract_v1(&authority.run_spec.attempt_id, &r2f1b)?;
        }
        for identity in &authority.run_spec.node_execution_identities {
            for attempt in &identity.provider_attempts {
                bridge_core::execution_policy::select_custody_plan_v1(
                    &r2f1b.contract,
                    &attempt.checkout,
                )
                .map_err(|error| BridgeError::ConfigInvalid {
                    reason: format!("R2f1b custody plan coverage is incomplete: {error}"),
                })?;
            }
        }
        authority.r2f1b = Some(r2f1b);
        Ok(self)
    }

    pub fn in_memory(request: WorkflowRunContext) -> Self {
        Self::new(
            request,
            Arc::new(
                bridge_core::diagnostics::InMemoryDiagnosticObserverFactory::new(64)
                    .expect("workflow diagnostic capacity is nonzero"),
            ),
        )
    }

    fn into_parts(self) -> WorkflowDiagnosticParts {
        (
            self.request,
            self.factory,
            self.prompt_dispatch,
            self.policy_trigger,
            self.frozen_authority,
            self.accounting,
        )
    }
}

type WorkflowDiagnosticParts = (
    WorkflowRunContext,
    Arc<dyn DiagnosticObserverFactory>,
    Option<PromptDispatchBarrier>,
    Option<PolicyTriggerBarrier>,
    Option<FrozenWorkflowAuthority>,
    Option<WorkflowAccountingInvocationV1>,
);

pub enum NodeTurnExit {
    Normal,
    Canceled,
    Error(BridgeError),
}

#[async_trait::async_trait]
pub trait NodeTurnCleanup: Send {
    /// Synchronously arm the terminal action before any later cancellation
    /// point (for example, flushing a rich-event sink). Compatibility
    /// implementations have no pre-settlement state and may ignore this.
    fn arm_exit(&mut self, _exit: &NodeTurnExit) {}

    /// Invoked once after prompt+drain on the node's exit branch. Each impl closes over what it owns
    /// (cold: backend+session for forget; warm: SessionManager+child+gen+op for finish/cancel/expire).
    async fn on_exit(self: Box<Self>, exit: NodeTurnExit);

    /// Result-bearing operation-owned cleanup. Compatibility implementations
    /// delegate to the legacy method; warm/observed owners override this so
    /// teardown settles before node-terminal observability.
    async fn on_exit_observed(
        self: Box<Self>,
        exit: NodeTurnExit,
        _observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<(), BridgeError> {
        self.on_exit(exit).await;
        Ok(())
    }
}

pub struct NodeTurn {
    /// Actual checkout selection, including inherited defaults. Required for accounting;
    /// legacy dispatchers may omit it only on unaccounted turns.
    pub selection: Option<(AgentId, EffectiveConfig)>,
    pub backend: Arc<dyn AgentBackend>,
    pub session: SessionId,
    pub seed: Option<String>, // warm-only; prepended to the node prompt parts (Slice-4 seed)
    pub cleanup: Box<dyn NodeTurnCleanup>,
}

#[async_trait::async_trait]
pub trait WorkflowNodeDispatcher: Send + Sync {
    async fn checkout(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
    ) -> Result<NodeTurn, BridgeError>;

    async fn checkout_observed(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        _observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<NodeTurn, BridgeError> {
        self.checkout(wf_id, node, run_id, ctx).await
    }

    /// Checkout a warm node turn with executor-selected config overrides.
    /// Dispatchers that configure model/effort/mode during checkout must forward
    /// these overrides; the default preserves legacy dispatchers by dropping them.
    async fn checkout_observed_with_overrides(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        _overrides: Option<AgentOverride>,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<NodeTurn, BridgeError> {
        self.checkout_observed(wf_id, node, run_id, ctx, observer)
            .await
    }

    /// Checkout a warm node turn bound to a pre-captured registry generation (Issue #212).
    /// Dispatchers backed by `SessionManager` should pin resolution to `bound` when present.
    #[allow(clippy::too_many_arguments)]
    async fn checkout_observed_with_overrides_bound(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        overrides: Option<AgentOverride>,
        _bound: Option<&BoundEntryUseV1>,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<NodeTurn, BridgeError> {
        self.checkout_observed_with_overrides(wf_id, node, run_id, ctx, overrides, observer)
            .await
    }
}

/// Uniform future type used in the per-run `FuturesUnordered` pool.
/// Each fan-out node is boxed to this type so `FuturesUnordered` can hold
/// futures of different async-block monomorphisations in one collection.
type NodeFut<'a> =
    std::pin::Pin<Box<dyn futures::Future<Output = TimedNodeCompletionV1> + Send + 'a>>;
type TimedNodeCompletionV1 = (NodeId, u64, Result<NodeRunOutput, AccountingFailureV1>);
type ReadyEventEvidenceValueV1 = (String, Option<String>, Option<PolicyTriggerBarrierResultV1>);
type ReadyEventEvidenceV1 = BTreeMap<NodeId, ReadyEventEvidenceValueV1>;

enum SchedulerWakeV1<T> {
    NodeCompletion(Option<T>),
    BarrierAcknowledgement(PolicyTriggerBarrierResultV1),
    Control(sa::SchedulerArmV1),
}

impl<T> SchedulerWakeV1<T> {
    fn arm(&self) -> sa::SchedulerArmV1 {
        match self {
            Self::NodeCompletion(_) => sa::SchedulerArmV1::DrainReadyNodeCompletions,
            Self::BarrierAcknowledgement(_) => {
                sa::SchedulerArmV1::DurableTriggerBarrierAcknowledgements
            }
            Self::Control(arm) => *arm,
        }
    }
}

macro_rules! scheduler_select_v1 {
    ($inflight:expr, $active:expr, $barrier:expr, $barrier_armed:expr, $ack:expr,
     $cancel:expr, $cancel_seen:expr, $schedule:expr, $started:expr, $grace:expr,
     $cutoff:expr, $proof:expr, $warning:expr, $wait:expr) => {{
        use crate::scheduler_arbitration::SchedulerArmV1 as Arm;
        use SchedulerWakeV1 as Wake;
        tokio::select! {
            biased;
            first = ($inflight).next(), if !($inflight).is_empty() =>
                Wake::NodeCompletion(first),
            barrier = async {
                ($barrier).as_mut().expect("the barrier arm is state-gated").await
            }, if $active && $barrier_armed => Wake::BarrierAcknowledgement(barrier),
            _ = std::future::ready(()), if $active && $ack =>
                Wake::Control(Arm::DurableTriggerBarrierAcknowledgements),
            _ = ($cancel).cancelled(), if $active && !$cancel_seen =>
                Wake::Control(Arm::WorkflowOrExternalCancellation),
            _ = wait_for_attempt_offset_v1($schedule, $started, $grace.unwrap_or(u64::MAX)),
                if $active && $grace.is_some() => Wake::Control(Arm::FixedGraceExpiry),
            _ = wait_for_attempt_offset_v1($schedule, $started, $cutoff.unwrap_or(u64::MAX)),
                if $active && $cutoff.is_some() => Wake::Control(Arm::AbsoluteCutoff),
            _ = std::future::ready(()), if $active && $proof =>
                Wake::Control(Arm::MechanicallyProvedImpossibility),
            _ = wait_for_attempt_offset_v1($schedule, $started, $warning), if $active =>
                Wake::Control(Arm::DueNoProgressSnapshots),
            _ = wait_for_attempt_offset_v1($schedule, $started, $wait),
                if $active && $wait != u64::MAX =>
                Wake::Control(Arm::WaitForNodeActivityControlOrClock),
        }
    }};
}

struct ArbitratedReadyBatchV1<T> {
    winner: sa::SchedulerArmV1,
    ready: Vec<(NodeId, u64, T)>,
    nodes_to_cancel: Vec<NodeId>,
    post_cutoff_nodes: HashSet<NodeId>,
    cutoff_applied: bool,
}

fn arbitrate_ready_batch_v1<T>(
    ready: Vec<(NodeId, u64, T)>,
    mut readiness: sa::SchedulerArbitrationReadinessV1,
    tie_facts: sa::SchedulerTieFactsV1,
) -> ArbitratedReadyBatchV1<T> {
    let mut ready = ready;
    readiness
        .ready_node_completions
        .extend(
            ready
                .iter()
                .map(|(node_id, ready_at_ms, _)| sa::ReadyNodeCompletionV1 {
                    node_id: node_id.clone(),
                    ready_at_ms: *ready_at_ms,
                }),
        );
    let cutoff_reached = readiness.absolute_cutoff_reached;
    let decision = sa::arbitrate_scheduler_v1(readiness, tie_facts);
    let cutoff_applied = matches!(
        decision.winner,
        sa::SchedulerArmV1::DrainReadyNodeCompletions | sa::SchedulerArmV1::AbsoluteCutoff
    ) && cutoff_reached;
    let post_cutoff_nodes = decision
        .post_cutoff_completions
        .iter()
        .map(|completion| completion.node_id.clone())
        .collect();
    ready.sort_by(|left, right| left.0.cmp(&right.0));
    ArbitratedReadyBatchV1 {
        winner: decision.winner,
        ready,
        nodes_to_cancel: decision.nodes_to_cancel_after_winner,
        post_cutoff_nodes,
        cutoff_applied,
    }
}

async fn wait_for_attempt_offset_v1(schedule: &AttemptScheduleV1, started_ms: u64, bound_ms: u64) {
    loop {
        let remaining_ms = schedule.observe(started_ms, bound_ms).remaining_ms;
        if remaining_ms == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(remaining_ms)).await;
    }
}

fn scheduler_cleanup_record_v1(
    transfer: &CleanupDeadlineTransferV1,
    preservation: cs::TypedWorktreePreservationV1,
    elapsed_ms: u64,
    deadline_ms: u64,
) -> Option<u64> {
    let observation = match transfer {
        CleanupDeadlineTransferV1::Transferred { recovery_owner, .. } => {
            ep::NodeCleanupObservationV1::Unsettled(deadline_ms, recovery_owner.clone())
        }
        CleanupDeadlineTransferV1::Unknown { result, proof, .. } => match proof {
            Some(proof) => ep::NodeCleanupObservationV1::UnsettledUnknownOwnerless(
                result.duration_ms,
                proof.clone(),
            ),
            None => ep::NodeCleanupObservationV1::UnsettledUnknownOwned(
                result.duration_ms,
                result.recovery_owner.clone()?,
            ),
        },
        CleanupDeadlineTransferV1::NotDue { .. } => return None,
    };
    match cs::WorkflowNodeCancellationSettlementV1::new(
        observation,
        elapsed_ms,
        deadline_ms,
        cs::CleanupOwnershipAuditV1::default(),
    )
    .after_preservation(preservation)
    .into_disposition()
    .ok()?
    .cleanup
    {
        ep::NodeCleanupV2::Partial { duration_ms, .. }
        | ep::NodeCleanupV2::Unknown { duration_ms, .. } => Some(duration_ms),
        _ => None,
    }
}

fn scheduler_impossibility_proof_v1(
    graph: &WorkflowGraph,
    done: &HashSet<String>,
    node_cancels: &BTreeMap<NodeId, CancellationToken>,
    stop_scheduling: bool,
) -> Option<mi::MechanicalImpossibilityProofV1> {
    let route = |node: &WorkflowNode| {
        if done.contains(node.id.as_str())
            || (stop_scheduling && !node_cancels.contains_key(&node.id))
        {
            mi::RouteStateV1::IrreversiblyClosed
        } else {
            mi::RouteStateV1::Open
        }
    };
    let terminal = graph.terminal()?;
    let routes = mi::ProducerFinalRouteObservationV1 {
        producer_routes: graph.nodes.iter().map(route).collect(),
        final_routes: vec![route(terminal)],
        terminal_result: if done.contains(terminal.id.as_str()) {
            mi::TerminalResultObservationV1::Present
        } else if stop_scheduling && !node_cancels.contains_key(&terminal.id) {
            mi::TerminalResultObservationV1::Absent
        } else {
            mi::TerminalResultObservationV1::Unknown
        },
    };
    mi::prove_mechanical_impossibility_v1(
        mi::MechanicalImpossibilityObservationV1::ProducerAndFinalRoutes(&routes),
    )
}

#[derive(Clone)]
struct NodeHarvestMeta {
    context: TurnContext,
    mode: HarvestSanitizationMode,
    capability: PrefixAttestationCapability,
    producer_id: String,
    status: PrefixAttestationStatus,
    origin: CompletionBodyOrigin,
}

struct NodeRunOutput {
    text: String,
    ok: bool,
    usage: Option<UsageSnapshot>,
    disposition: NodeDisposition,
    primary_error: Option<BridgeError>,
    harvest: NodeHarvestMeta,
    candidate_completion: Option<CandidateCompletionV1>,
}

// Successful candidates project the shared node decision after harvest and policy
// selection (NodeCompletion). The CLI separately arbitrates the run result.
// The existing transaction publishes progress, checkpoint and journal together.
struct CandidateCompletionV1 {
    store: Arc<dyn TaskStore>,
    task: bridge_core::ids::TaskId,
    node: NodeId,
    expected: CandidateProgressV1,
}
impl CandidateCompletionV1 {
    async fn publish(
        self,
        output: CandidateOutputV1,
        terminal_json: Option<&str>,
        policy_trigger_json: Option<&str>,
    ) -> Result<CandidateProgressV1, BridgeError> {
        let mut next = self.expected.clone();
        next.terminal = Some(output);
        let operation = OperationId::parse(format!(
            "candidate-{}",
            self.expected
                .visits
                .last()
                .ok_or(BridgeError::InvalidStateTransition)?
                .cold_context
                .as_str()
        ))?;
        self.store
            .complete_candidate_v2(
                &self.task,
                &self.node,
                &self.expected,
                &next,
                &operation,
                bridge_core::task_store::system_wall_now_ms(),
                terminal_json,
                policy_trigger_json,
            )
            .await?;
        Ok(next)
    }
}

#[allow(clippy::too_many_arguments)]
fn node_harvest_meta_from_context(
    context: TurnContext,
    node: &WorkflowNode,
    capability: PrefixAttestationCapability,
    status: PrefixAttestationStatus,
    origin: CompletionBodyOrigin,
) -> NodeHarvestMeta {
    NodeHarvestMeta {
        context,
        mode: node.harvest_sanitization.unwrap_or_default(),
        capability,
        producer_id: node.agent.as_str().to_string(),
        status,
        origin,
    }
}

#[allow(clippy::too_many_arguments)]
fn node_harvest_meta(
    wf_id: &str,
    node: &WorkflowNode,
    run_id: &str,
    ctx: &WorkflowRunContext,
    attempt: u32,
    capability: PrefixAttestationCapability,
    status: PrefixAttestationStatus,
    origin: CompletionBodyOrigin,
) -> Result<NodeHarvestMeta, BridgeError> {
    Ok(node_harvest_meta_from_context(
        node_turn_context(wf_id, node, run_id, ctx, None, None, None, attempt)?,
        node,
        capability,
        status,
        origin,
    ))
}

#[allow(clippy::too_many_arguments)]
fn node_run_output(
    wf_id: &str,
    node: &WorkflowNode,
    run_id: &str,
    ctx: &WorkflowRunContext,
    text: String,
    ok: bool,
    usage: Option<UsageSnapshot>,
    disposition: NodeDisposition,
    origin: CompletionBodyOrigin,
) -> Result<NodeRunOutput, BridgeError> {
    Ok(NodeRunOutput {
        text,
        ok,
        usage,
        disposition,
        primary_error: None,
        candidate_completion: None,
        // attempt=0 denotes a pre-attempt synthetic exit, not a real
        // backend prompt attempt.
        harvest: node_harvest_meta(
            wf_id,
            node,
            run_id,
            ctx,
            0,
            PrefixAttestationCapability::default(),
            PrefixAttestationStatus::default(),
            origin,
        )?,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeDisposition {
    Completed,
    CompletedDegraded,
    Failed,
    Canceled,
    SkippedDependency,
    NotStartedPolicy,
}

impl NodeDisposition {
    fn from_turn(outcome: &TurnOutcome) -> Self {
        match outcome {
            TurnOutcome::Success => Self::Completed,
            TurnOutcome::Failed(_) => Self::Failed,
            TurnOutcome::Canceled => Self::Canceled,
        }
    }

    fn workflow_outcome(self) -> WorkflowOutcome {
        match self {
            Self::Completed => WorkflowOutcome::Completed,
            Self::CompletedDegraded => WorkflowOutcome::CompletedDegraded,
            Self::Failed | Self::SkippedDependency | Self::NotStartedPolicy => {
                WorkflowOutcome::Failed
            }
            Self::Canceled => WorkflowOutcome::Canceled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkflowCleanupDisposition {
    Complete,
    Retained,
    Preserved,
    Unknown,
    Failed,
    NotNeeded,
}

impl WorkflowCleanupDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Retained => "retained",
            Self::Preserved => "preserved",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
            Self::NotNeeded => "not_needed",
        }
    }
}

struct WorkflowCleanupTracker {
    clock: Arc<dyn bridge_core::attempt_activity::MonotonicClock>,
    state: std::sync::Mutex<WorkflowCleanupState>,
}

impl Default for WorkflowCleanupTracker {
    fn default() -> Self {
        Self::new(Arc::new(
            bridge_core::attempt_activity::SystemMonotonicClock::start(),
        ))
    }
}

#[derive(Default)]
struct WorkflowCleanupState {
    observed: u32,
    failed: bool,
    disposition: BackendCleanupDispositionV1,
    intervals: Vec<(u64, u64)>,
    nodes: BTreeMap<NodeId, NodeCleanupState>,
}

#[derive(Default)]
struct NodeCleanupState {
    observed: u32,
    failed: bool,
    disposition: BackendCleanupDispositionV1,
    intervals: Vec<(u64, u64)>,
    failure: Option<BridgeError>,
    last_result: Option<Result<BackendCleanupDispositionV1, BridgeError>>,
    /// The sessions this node configured, and the backend that owns each one's checkout
    /// (slice 2c2, P3).
    ///
    /// A `Vec` rather than an `Option`, because a node's attempts can be served by DIFFERENT
    /// backend instances: a transient failure invalidates the registry entry and the retry
    /// resolves a fresh one, whose checkout map knows nothing about the previous instance's
    /// retained entry. Settling only the last one would strand every earlier attempt's checkout.
    checkouts: Vec<WorkflowCheckoutOwnerV1>,
}

/// One materialized checkout of the workflow, and the backend entitled to dispose of it.
///
/// **The executor deliberately does not know whether a checkout exists.** It records every session
/// it successfully configured and lets the worktree layer answer `NoCheckoutUnderCustody` for the
/// ones it does not own — which is every V2 session and every non-worktree backend. That is the
/// fail-closed direction: a session the executor forgot to record is a checkout nobody settles,
/// whereas a session it records needlessly costs one map lookup.
#[derive(Clone)]
struct WorkflowCheckoutOwnerV1 {
    session: SessionId,
    backend: Arc<dyn AgentBackend>,
}

impl WorkflowCheckoutOwnerV1 {
    /// Same session AND same backend instance. Both halves matter: the same session id served by
    /// two backend instances is two map entries to settle, and one backend serving two sessions is
    /// two checkouts.
    fn is_same_owner(&self, other: &Self) -> bool {
        self.session == other.session && Arc::ptr_eq(&self.backend, &other.backend)
    }
}

impl WorkflowCleanupTracker {
    fn new(clock: Arc<dyn bridge_core::attempt_activity::MonotonicClock>) -> Self {
        Self {
            clock,
            state: std::sync::Mutex::new(WorkflowCleanupState::default()),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.clock.elapsed_ms()
    }

    fn record(
        &self,
        node: &NodeId,
        started_ms: u64,
        result: &Result<BackendCleanupDispositionV1, BridgeError>,
    ) {
        self.record_interval(node, started_ms, self.elapsed_ms(), result);
    }

    fn record_interval(
        &self,
        node: &NodeId,
        started_ms: u64,
        finished_ms: u64,
        result: &Result<BackendCleanupDispositionV1, BridgeError>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.observed = state.observed.saturating_add(1);
        state.failed |= result.is_err();
        if let Ok(disposition) = result {
            state.disposition = state.disposition.combine(*disposition);
        }
        state.intervals.push((started_ms, finished_ms));
        let node_state = state.nodes.entry(node.clone()).or_default();
        node_state.last_result = Some(result.clone());
        node_state.observed = node_state.observed.saturating_add(1);
        node_state.failed |= result.is_err();
        if let Ok(disposition) = result {
            node_state.disposition = node_state.disposition.combine(*disposition);
        }
        node_state.intervals.push((started_ms, finished_ms));
        if node_state.failure.is_none() {
            node_state.failure = result.as_ref().err().cloned();
        }
    }

    /// Register a session whose checkout the workflow-level disposition owns (slice 2c2, R-9).
    ///
    /// **Extends the tracker rather than building a parallel registry**, per the brief's R-9: this
    /// value is already `Arc`, already `Mutex`-interior, already keyed by `NodeId`, and already
    /// written from inside node futures, so the ~45 existing call sites need no plumbing at all.
    /// A second registry would need every one of them threaded again and would have to be kept in
    /// step with this one's node keys.
    fn record_checkout(&self, node: &NodeId, session: &SessionId, backend: &Arc<dyn AgentBackend>) {
        let owner = WorkflowCheckoutOwnerV1 {
            session: session.clone(),
            backend: backend.clone(),
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let node_state = state.nodes.entry(node.clone()).or_default();
        if !node_state
            .checkouts
            .iter()
            .any(|existing| existing.is_same_owner(&owner))
        {
            node_state.checkouts.push(owner);
        }
    }

    /// Every materialized checkout of the workflow, in deterministic node order.
    ///
    /// §5.1 requires the settlement to reach **every** one, "including nodes that completed
    /// earlier" — and, per P6, including nodes whose session a context-free entry already tore
    /// down mid-run. Both fall out of reading the tracker rather than the live scheduler state:
    /// a recorded owner is never removed.
    fn materialized_checkouts(&self) -> Vec<(NodeId, WorkflowCheckoutOwnerV1)> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .nodes
            .iter()
            .flat_map(|(node, node_state)| {
                node_state
                    .checkouts
                    .iter()
                    .map(move |owner| (node.clone(), owner.clone()))
            })
            .collect()
    }

    fn node_observation(&self, node: &NodeId) -> (NodeCleanupV1, Option<BridgeError>) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(node_state) = state.nodes.get(node) else {
            return (
                NodeCleanupV1 {
                    disposition: NodeCleanupDispositionV1::NotNeeded,
                    duration_ms: 0,
                },
                None,
            );
        };
        let disposition = if node_state.failed {
            NodeCleanupDispositionV1::Failed
        } else if node_state.observed == 0 {
            NodeCleanupDispositionV1::NotNeeded
        } else {
            match node_state.disposition {
                BackendCleanupDispositionV1::Complete => NodeCleanupDispositionV1::Complete,
                BackendCleanupDispositionV1::Retained
                | BackendCleanupDispositionV1::Preserved
                | BackendCleanupDispositionV1::Unknown => NodeCleanupDispositionV1::UnknownLegacy,
            }
        };
        (
            NodeCleanupV1 {
                disposition,
                duration_ms: interval_union_ms(node_state.intervals.clone()),
            },
            node_state.failure.clone(),
        )
    }

    fn observation(&self) -> (WorkflowCleanupDisposition, u64) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let disposition = if state.failed {
            WorkflowCleanupDisposition::Failed
        } else if state.observed == 0 {
            WorkflowCleanupDisposition::NotNeeded
        } else {
            match state.disposition {
                BackendCleanupDispositionV1::Complete => WorkflowCleanupDisposition::Complete,
                BackendCleanupDispositionV1::Retained => WorkflowCleanupDisposition::Retained,
                BackendCleanupDispositionV1::Preserved => WorkflowCleanupDisposition::Preserved,
                BackendCleanupDispositionV1::Unknown => WorkflowCleanupDisposition::Unknown,
            }
        };
        let duration_ms = interval_union_ms(state.intervals.clone());
        (disposition, duration_ms)
    }
}

/// R2f1b §5.1's global-outcome test, as a pure function (slice 2c2, P3).
///
/// > "After every node is terminal, an **all-healthy** global workflow outcome may mint deletion
/// > capabilities ... Any failed, degraded, canceled, timed-out, mechanically impossible, or
/// > cleanup-ambiguous global outcome runs `preserve_after_cancel` for every materialized
/// > checkout, including nodes that completed earlier."
///
/// **Extracted rather than written inline, and that is evidence discipline rather than style.**
/// Two of the four clauses cannot be discriminated through the executor's own graph shapes: a
/// `WorkflowGraph` has exactly one terminal node (`graph.terminal()` is the first node nothing
/// references), so a run whose terminal node COMPLETED while a sibling FAILED is not constructible
/// from the node/edge vocabulary available to this slice — a failed dependency skips its
/// dependents, and two unreferenced nodes are not a legal graph. The clause is still required by
/// §5.1 (fan-out under `bounded_independent` is exactly that shape, and it is a later slice's), so
/// it is kept and pinned HERE, where every clause has a discriminating case.
///
/// The conjunction, clause by clause:
///
/// * `outcome == Completed` — `CompletedDegraded` is named as a preserving outcome by §5.1 in its
///   own right, so "completed" is not enough;
/// * every node disposition is `Completed` — the sibling clause above, which also covers skipped,
///   not-started-by-policy, timed-out and canceled nodes;
/// * no node cleanup failed — §5.1's "cleanup-ambiguous" outcome;
/// * the run was not cancelled — tested independently of the terminal disposition, because a
///   cancellation can land after the terminal node completed.
///
/// The preservation REASON is `Cancellation` only when the run really was cancelled: it lands in a
/// durable R2f2 claim, and a failure recorded as a cancellation misattributes the work.
fn workflow_checkout_outcome(
    outcome: &WorkflowOutcome,
    cleanup: WorkflowCleanupDisposition,
    cancelled: bool,
    node_dispositions: impl Iterator<Item = NodeDisposition>,
) -> WorkflowCheckoutOutcomeV1 {
    let globally_healthy = *outcome == WorkflowOutcome::Completed
        && matches!(
            cleanup,
            WorkflowCleanupDisposition::Complete | WorkflowCleanupDisposition::NotNeeded
        )
        && !cancelled
        && node_dispositions
            .into_iter()
            .all(|disposition| disposition == NodeDisposition::Completed);
    if globally_healthy {
        return WorkflowCheckoutOutcomeV1::GloballyHealthy;
    }
    if cancelled || *outcome == WorkflowOutcome::Canceled {
        return WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::Cancellation);
    }
    WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::NodeFailure)
}

/// The preserving outcome for a terminal executor error. An error is not a cancellation merely
/// because it happened on a cancellation-aware path: the reason becomes durable claim evidence,
/// so only an observed workflow cancellation may use the cancellation label.
fn terminal_error_checkout_outcome(cancelled: bool) -> WorkflowCheckoutOutcomeV1 {
    WorkflowCheckoutOutcomeV1::NotHealthy(if cancelled {
        CheckoutPreservationReasonV1::Cancellation
    } else {
        CheckoutPreservationReasonV1::NodeFailure
    })
}

/// Settle every owner recorded by the workflow cleanup tracker exactly once for this executor
/// path. The tracker deduplicates an exact `(node, session, backend)` re-record and is never
/// cleared, so this covers checkouts whose node-level cleanup already ran too.
async fn settle_materialized_workflow_checkouts(
    cleanup_tracker: &WorkflowCleanupTracker,
    checkout_outcome: WorkflowCheckoutOutcomeV1,
) {
    for (checkout_node, owner) in cleanup_tracker.materialized_checkouts() {
        let settled = owner
            .backend
            .settle_workflow_checkout_v1(&owner.session, checkout_outcome)
            .await;
        match &settled {
            CheckoutSettlementV1::NoCheckoutUnderCustody => {}
            settled => tracing::info!(
                node = checkout_node.as_str(),
                session = owner.session.as_str(),
                ?checkout_outcome,
                ?settled,
                "R2f1b workflow-level checkout disposition settled"
            ),
        }
    }
}

/// Maximum time `settle_error_before_yield!` waits for post-deadline checkout
/// preservation or settlement when a sibling's custody lock is contended.
const POST_DEADLINE_CUSTODY_BOUND_MS: u64 = 5_000;

/// Settle every owner recorded by the workflow cleanup tracker concurrently,
/// bounded on `schedule` so a single contended custody lock cannot block other
/// siblings or hang error emission after a cleanup deadline.
async fn settle_materialized_workflow_checkouts_bounded(
    cleanup_tracker: &WorkflowCleanupTracker,
    checkout_outcome: WorkflowCheckoutOutcomeV1,
    schedule: &AttemptScheduleV1,
    started_ms: u64,
    bound_ms: u64,
) {
    let mut pending = FuturesUnordered::new();
    let mut active_nodes = HashSet::new();
    for (checkout_node, owner) in cleanup_tracker.materialized_checkouts() {
        active_nodes.insert(checkout_node.clone());
        pending.push(async move {
            let settled = owner
                .backend
                .settle_workflow_checkout_v1(&owner.session, checkout_outcome)
                .await;
            (checkout_node, owner.session, settled)
        });
    }
    if pending.is_empty() {
        return;
    }
    let due_ms = schedule
        .observe(started_ms, u64::MAX)
        .elapsed_ms
        .saturating_add(bound_ms);
    while !pending.is_empty() {
        tokio::select! {
            biased;
            done = pending.next() => {
                let Some((checkout_node, session, settled)) = done else {
                    break;
                };
                active_nodes.remove(&checkout_node);
                match &settled {
                    CheckoutSettlementV1::NoCheckoutUnderCustody => {}
                    settled => tracing::info!(
                        node = checkout_node.as_str(),
                        session = session.as_str(),
                        ?checkout_outcome,
                        ?settled,
                        "R2f1b workflow-level checkout disposition settled"
                    ),
                }
            }
            _ = wait_for_attempt_offset_v1(schedule, started_ms, due_ms) => {
                tracing::warn!(
                    remaining_nodes = ?active_nodes.iter().map(|n| n.as_str()).collect::<Vec<_>>(),
                    bound_ms,
                    "bounded workflow checkout settlement expired while custody lock remained pending"
                );
                break;
            }
        }
    }
}

/// Transfer cleanup-deadline custody for every in-flight materialized checkout and
/// cancel `post_transfer_terminalizers` **only** for siblings whose transfer was
/// confirmed by `scheduler_cleanup_record_v1`.
///
/// Checkout preservation runs concurrently across siblings and is bounded on
/// `schedule` so one contended custody lock cannot block another sibling from
/// transferring or hang error emission.
///
/// Returns `(confirmed_transferred_nodes, had_untransferred_node, first_error)`.
#[allow(clippy::too_many_arguments)]
async fn transfer_cleanup_deadline_for_nodes(
    cleanup_tracker: &WorkflowCleanupTracker,
    cleanup_clock: &dyn bridge_core::attempt_activity::MonotonicClock,
    schedule: &AttemptScheduleV1,
    started_ms: u64,
    node_cancels: &BTreeMap<NodeId, CancellationToken>,
    post_transfer_terminalizers: &BTreeMap<NodeId, CancellationToken>,
    retained_cleanup_transfers: &mut Vec<
        bridge_core::retained_resource_flight::CleanupDeadlineTransferV1,
    >,
    anchor: u64,
    deadline: u64,
    log_declined: bool,
) -> (HashSet<NodeId>, bool, Option<BridgeError>) {
    use ep::WorktreePreservationDispositionV1 as Preservation;

    let eligible: Vec<_> = cleanup_tracker
        .materialized_checkouts()
        .into_iter()
        .filter(|(node, _)| node_cancels.contains_key(node))
        .collect();
    let mut dispositions: HashMap<NodeId, Preservation> = HashMap::with_capacity(eligible.len());
    {
        let mut preserving = FuturesUnordered::new();
        for (node, owner) in &eligible {
            let node = node.clone();
            let owner = owner.clone();
            preserving.push(async move {
                let disposition = match owner
                    .backend
                    .preserve_checkout_v1(
                        &owner.session,
                        CheckoutPreservationReasonV1::Cancellation,
                    )
                    .await
                {
                    CheckoutPreservationV1::NoCheckoutUnderCustody => Preservation::NotNeeded,
                    CheckoutPreservationV1::Preserved => Preservation::Preserved,
                    _ => Preservation::Unknown,
                };
                (node, disposition)
            });
        }
        let preserve_due_ms = schedule
            .observe(started_ms, u64::MAX)
            .elapsed_ms
            .saturating_add(POST_DEADLINE_CUSTODY_BOUND_MS);
        while !preserving.is_empty() {
            tokio::select! {
                biased;
                done = preserving.next() => {
                    let Some((node, disposition)) = done else {
                        break;
                    };
                    dispositions.insert(node, disposition);
                }
                _ = wait_for_attempt_offset_v1(schedule, started_ms, preserve_due_ms) => {
                    let stalled: Vec<_> = eligible
                        .iter()
                        .filter(|(node, _)| !dispositions.contains_key(node))
                        .map(|(node, _)| node.as_str())
                        .collect();
                    tracing::warn!(
                        stalled_nodes = ?stalled,
                        bound_ms = POST_DEADLINE_CUSTODY_BOUND_MS,
                        "checkout preservation bound expired during cleanup-deadline transfer; recording Unknown"
                    );
                    break;
                }
            }
        }
    }

    let now = cleanup_clock.elapsed_ms();
    let mut transferred_nodes = HashSet::new();
    let mut represented_nodes = HashSet::new();
    let mut first_error = None;
    for (node, owner) in eligible {
        represented_nodes.insert(node.clone());
        let disposition = dispositions.remove(&node).unwrap_or(Preservation::Unknown);
        let transfer = match owner.backend.transfer_cleanup_deadline_v1(
            &owner.session,
            BoundedRecoveryReasonV1::new("workflow cleanup deadline")
                .expect("static recovery reason is bounded"),
        ) {
            Ok(transfer) => transfer,
            Err(error) => {
                if log_declined {
                    tracing::warn!(
                        node = node.as_str(),
                        error = ?error,
                        "cleanup deadline transfer declined during workflow error drain"
                    );
                }
                first_error.get_or_insert(error);
                continue;
            }
        };
        if scheduler_cleanup_record_v1(
            &transfer,
            cs::TypedWorktreePreservationV1::new(ep::WorktreePreservationResultV1 {
                disposition,
                custody_id: None,
                claim_digest: None,
            })
            .expect("scheduler preservation is terminal"),
            now.saturating_sub(anchor),
            deadline,
        )
        .is_some()
        {
            cleanup_tracker.record_interval(
                &node,
                anchor,
                now,
                &Ok(BackendCleanupDispositionV1::Unknown),
            );
            transferred_nodes.insert(node);
        }
        retained_cleanup_transfers.push(transfer);
    }
    let had_untransferred = node_cancels
        .keys()
        .any(|node| !transferred_nodes.contains(node));
    // Guard against terminalizing any node not represented in materialized checkouts.
    transferred_nodes.retain(|node| represented_nodes.contains(node));
    for node in &transferred_nodes {
        if let Some(terminalizer) = post_transfer_terminalizers.get(node) {
            terminalizer.cancel();
        }
    }
    (transferred_nodes, had_untransferred, first_error)
}

fn interval_union_ms(mut intervals: Vec<(u64, u64)>) -> u64 {
    intervals.sort_unstable_by_key(|(started, _)| *started);
    let mut total = 0_u64;
    if let Some((mut current_start, mut current_end)) = intervals.first().copied() {
        for (started, finished) in intervals.into_iter().skip(1) {
            if started <= current_end {
                current_end = current_end.max(finished);
            } else {
                total = total.saturating_add(current_end.saturating_sub(current_start));
                current_start = started;
                current_end = finished;
            }
        }
        total = total.saturating_add(current_end.saturating_sub(current_start));
    }
    total
}

async fn cleanup_warm_turn(
    node: &NodeId,
    cleanup: Box<dyn NodeTurnCleanup>,
    exit: NodeTurnExit,
    observer: Arc<dyn DiagnosticObserver>,
    tracker: &WorkflowCleanupTracker,
) -> Result<(), BridgeError> {
    let started_ms = tracker.elapsed_ms();
    let result = cleanup.on_exit_observed(exit, observer).await;
    let tracked = result
        .as_ref()
        .map(|_| BackendCleanupDispositionV1::Complete)
        .map_err(Clone::clone);
    tracker.record(node, started_ms, &tracked);
    result
}

const WORKFLOW_PREFLIGHT_PROMPT: &str = "Reply with exactly PONG and nothing else.";
const PREFLIGHT_OBSERVER_ATTEMPT_BASE: u32 = 10_000;

fn is_exact_preflight_pong(text: &str) -> bool {
    text == "PONG"
}

type PreflightCacheEntry = Arc<tokio::sync::OnceCell<Result<PreflightDecision, PreflightFailure>>>;
type PreflightCache = Arc<tokio::sync::Mutex<HashMap<String, PreflightCacheEntry>>>;

#[derive(Clone)]
enum PreflightSource<'a> {
    Legacy {
        entry: Arc<AgentEntry>,
        bound: Option<Arc<BoundEntryUseV1>>,
    },
    Bound {
        authority: &'a FrozenWorkflowAuthority,
        identity: &'a FrozenNodeExecutionIdentityV1,
    },
}

impl PreflightSource<'_> {
    fn agent(&self) -> &bridge_core::ids::AgentId {
        match self {
            Self::Legacy { entry, .. } => &entry.id,
            Self::Bound { identity, .. } => &identity.selection.agent,
        }
    }

    fn preflight(&self) -> bool {
        match self {
            Self::Legacy { entry, .. } => entry.preflight,
            Self::Bound { identity, .. } => identity.selection.preflight,
        }
    }

    fn frozen_controls(&self) -> Option<&ep::FrozenWorkflowControlsV1> {
        match self {
            Self::Legacy { .. } => None,
            Self::Bound { authority, .. } => Some(&authority.run_spec.controls),
        }
    }

    fn primary_model(&self) -> Option<String> {
        match self {
            Self::Legacy { entry, .. } => entry.model.clone(),
            Self::Bound { identity, .. } => identity.selection.effective_model.clone(),
        }
    }

    fn candidates(&self) -> Vec<Option<String>> {
        match self {
            Self::Legacy { entry, .. } => WorkflowExecutor::preflight_candidates(entry),
            Self::Bound { identity, .. } => identity.selection.candidates(),
        }
    }

    fn cache_key(&self) -> String {
        match self {
            Self::Legacy { entry, bound } => format!(
                "legacy:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}",
                bound.as_ref().and_then(|b| b.registry_generation()),
                entry.id,
                entry.model,
                entry.effort,
                entry.mode,
                entry.fallback_models
            ),
            Self::Bound { identity, .. } => {
                let mut effect_bytes = Vec::new();
                for attempt in &identity.provider_attempts {
                    if matches!(
                        attempt.logical_session,
                        FrozenProviderLogicalSessionV1::Preflight { .. }
                    ) {
                        effect_bytes
                            .extend_from_slice(attempt.effect.effect_digest.as_str().as_bytes());
                    }
                }
                let effect_set = Sha256HexV1::digest(&effect_bytes);
                format!(
                    "v2:{}:{}:{}",
                    identity.selection.agent.as_str(),
                    identity.selection.selection_digest.as_str(),
                    effect_set.as_str()
                )
            }
        }
    }
}

#[derive(Clone, Debug)]
struct PreflightDecision {
    selected_model: Option<String>,
    substituted_from: Option<String>,
    candidate_ordinal: u16,
}

#[derive(Clone, Debug)]
enum PreflightFailure {
    Canceled,
    Accounting(AccountingFailureV1),
    Hard {
        message: String,
        failure_class: FailureClass,
        retain_in_run_cache: bool,
    },
}

impl PreflightFailure {
    fn retain_in_run_cache(&self) -> bool {
        matches!(
            self,
            Self::Accounting(_)
                | Self::Hard {
                    retain_in_run_cache: true,
                    ..
                }
        )
    }
}

#[derive(Clone, Debug)]
struct AttemptSummary {
    attempt: u32,
    model: Option<String>,
    duration: std::time::Duration,
    usage: Option<UsageSnapshot>,
    reason: String,
}

fn model_label(model: Option<&str>) -> String {
    model.unwrap_or("<default>").to_string()
}

fn usage_label(usage: Option<&UsageSnapshot>) -> String {
    match usage {
        Some(usage) => format!(
            "used={:?}, size={:?}, total_tokens={:?}",
            usage.used,
            usage.size,
            usage
                .terminal
                .as_ref()
                .map(|terminal| terminal.total_tokens)
        ),
        None => "usage=n/a".to_string(),
    }
}

fn format_attempt_summaries(attempts: &[AttemptSummary]) -> String {
    attempts
        .iter()
        .map(|attempt| {
            format!(
                "attempt {} model={} duration_ms={} {} reason={}",
                attempt.attempt,
                model_label(attempt.model.as_deref()),
                attempt.duration.as_millis(),
                usage_label(attempt.usage.as_ref()),
                attempt.reason
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn stream_dropped_error() -> BridgeError {
    BridgeError::agent_crashed("backend stream ended before terminal Done")
}

async fn record_synthetic_failure(
    observer: &Arc<dyn DiagnosticObserver>,
    phase: bridge_core::diagnostics::DiagnosticPhase,
    code: &'static str,
    class: bridge_core::diagnostics::DiagnosticFailureClass,
    summary: impl Into<String>,
    causes: Vec<String>,
) {
    use bridge_core::diagnostics::{
        diagnostic_timestamp_ms, DiagnosticEvent, DiagnosticRedactor, FailureDiagnostic,
        FailureDiagnosticInput, FailureDisposition, PersistedPhaseTransition,
        PersistedPhaseTransitionInput, PhaseStatus,
    };

    let redactor = DiagnosticRedactor::default();
    let started = PersistedPhaseTransition::build_static_code(
        PersistedPhaseTransitionInput {
            phase,
            status: PhaseStatus::Started,
            at_ms: diagnostic_timestamp_ms(),
            operation: None,
            code: None,
            auth: None,
        },
        Some(code),
        &redactor,
    )
    .and_then(|transition| DiagnosticEvent::new(transition, None));
    if let Ok(event) = started {
        let _ = observer.record(event).await;
    }

    let failure = FailureDiagnostic::build_static_code(
        FailureDiagnosticInput {
            failed_phase: phase,
            last_completed_phase: match phase {
                bridge_core::diagnostics::DiagnosticPhase::PromptFinish => {
                    Some(bridge_core::diagnostics::DiagnosticPhase::PromptStream)
                }
                bridge_core::diagnostics::DiagnosticPhase::PromptStream => {
                    Some(bridge_core::diagnostics::DiagnosticPhase::PromptStart)
                }
                _ => None,
            },
            class,
            disposition: FailureDisposition::Fatal,
            code: code.to_string(),
            summary: summary.into(),
            causes,
            stderr_observed: false,
            stderr_line_count: 0,
            stderr_scope: None,
            stderr_tail: None,
            stderr_redaction: None,
            retry_after_ms: None,
            reset_at_ms: None,
            prompt_may_have_been_accepted: matches!(
                phase,
                bridge_core::diagnostics::DiagnosticPhase::PromptStart
                    | bridge_core::diagnostics::DiagnosticPhase::PromptStream
                    | bridge_core::diagnostics::DiagnosticPhase::PromptFinish
                    | bridge_core::diagnostics::DiagnosticPhase::Teardown
            ),
        },
        code,
        &redactor,
    )
    .and_then(|failure| {
        PersistedPhaseTransition::build_static_code(
            PersistedPhaseTransitionInput {
                phase,
                status: PhaseStatus::Failed,
                at_ms: diagnostic_timestamp_ms(),
                operation: None,
                code: None,
                auth: None,
            },
            Some(code),
            &redactor,
        )
        .and_then(|transition| DiagnosticEvent::new(transition, Some(failure)))
    });
    if let Ok(event) = failure {
        let _ = observer.record(event).await;
    }
}
#[derive(Clone, Copy)]
enum ColdCleanupAction {
    Forget,
    Release,
}

/// How a cold node/preflight attempt is leaving, as the checkout-disposition decision sees it.
///
/// **This enum IS the outcome→disposition selection (slice 2c1, repair RC).** Before it, only the
/// four sites the brief enumerated raised `Preserve`; every other non-success cold teardown —
/// configure failure, cancel-after-configure, attestation failure, prompt failure, stream failure,
/// empty final, `Done(cancelled)` — reached `cleanup_cold_session` with the cell still at
/// `Reclaim`, so the flight-side barrier no-opped.
///
/// **What that cost, stated precisely, because it is NOT a deletion hole.** The gate refused those
/// removals anyway (the record's presence is what it keys on) and `WtState::Retained` refuses reuse,
/// so no checkout was deleted and none was handed to a later session. What was lost is
/// RECOVERY-EVIDENCE QUALITY: the checkout stayed `LiveProtected` forever with no
/// `PreservedWorktreeClaimV1` beside it, so an R2f2 disposition would find work it cannot attribute
/// to an execution, an attempt, a node, or a moment. Minting that claim on failure is this slice's
/// charter, which is why the fix is in scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColdExitV1 {
    /// The attempt produced its result. **Not** a checkout disposition (§5.1): the checkout stays
    /// `LiveProtected` under the workflow-level disposition flight that 2c2 owns.
    Success,
    /// Any non-success exit that is not a cancellation.
    Failure,
    /// The run, node, or session was cancelled.
    Cancellation,
}

impl ColdExitV1 {
    /// The one place an exit becomes a preservation reason. `Success` maps to nothing at all —
    /// there is no "preserve on success" arm to add by accident.
    fn preservation_reason(self) -> Option<CheckoutPreservationReasonV1> {
        match self {
            Self::Success => None,
            Self::Failure => Some(CheckoutPreservationReasonV1::NodeFailure),
            Self::Cancellation => Some(CheckoutPreservationReasonV1::Cancellation),
        }
    }
}

/// R2f1b §5.1 step 6 — the caller half of the preservation barrier (slice 2c1).
///
/// Every cold exit site calls this (directly, or through
/// [`preserve_then_cleanup_cold_session`]) BEFORE its first session signal, because those signals
/// are what §5.1 orders preservation against: "Only then may session cancel or a resource signal
/// occur." Sites that issue a `cancel_observed` of their own call it explicitly, ahead of the
/// cancel; sites whose only signal is the cleanup use the wrapper.
///
/// It is intentionally infallible from the caller's point of view. No arm of
/// [`CheckoutPreservationV1`] authorizes a removal, so there is no branch here that could make the
/// node's outcome worse; and a preservation that came back ambiguous or refused must not convert a
/// node cancellation into a node failure, because the checkout is protected either way (the
/// fail-closed deletion gate keys on the record's presence, not on this answer).
async fn preserve_checkout_before_signal(
    backend: &Arc<dyn AgentBackend>,
    node: &NodeId,
    session: &SessionId,
    exit: ColdExitV1,
) {
    let Some(reason) = exit.preservation_reason() else {
        return;
    };
    let outcome = backend.preserve_checkout_v1(session, reason).await;
    debug_assert!(
        outcome.is_protective(),
        "no preservation outcome may license a removal"
    );
    match &outcome {
        CheckoutPreservationV1::NoCheckoutUnderCustody => {}
        settled => tracing::info!(
            node = node.as_str(),
            session = session.as_str(),
            ?reason,
            ?settled,
            "R2f1b preservation barrier settled before the session teardown signal"
        ),
    }
}

/// `preserve_checkout_before_signal` immediately followed by `cleanup_cold_session`, for the sites
/// whose FIRST session signal is the cleanup itself.
///
/// Every non-success cold teardown goes through here or through an explicit barrier call ahead of
/// its own `cancel_observed`; the two are the same decision, differing only in where the site's
/// first signal is.
async fn preserve_then_cleanup_cold_session(
    node: &NodeId,
    backend: &Arc<dyn AgentBackend>,
    session: &SessionId,
    observer: &Arc<dyn DiagnosticObserver>,
    action: ColdCleanupAction,
    tracker: &WorkflowCleanupTracker,
    exit: ColdExitV1,
) -> Result<BackendCleanupDispositionV1, BridgeError> {
    preserve_checkout_before_signal(backend, node, session, exit).await;
    cleanup_cold_session(node, backend, session, observer, action, tracker).await
}

async fn cleanup_cold_session(
    node: &NodeId,
    backend: &Arc<dyn AgentBackend>,
    session: &SessionId,
    observer: &Arc<dyn DiagnosticObserver>,
    action: ColdCleanupAction,
    tracker: &WorkflowCleanupTracker,
) -> Result<BackendCleanupDispositionV1, BridgeError> {
    let started_ms = tracker.elapsed_ms();
    let result = match action {
        ColdCleanupAction::Forget => {
            backend
                .forget_session_observed(session, observer.clone())
                .await
        }
        ColdCleanupAction::Release => {
            backend
                .release_session_observed(session, observer.clone())
                .await
        }
    };
    tracker.record(node, started_ms, &result);
    result
}

async fn cancel_and_forget_preflight_session(
    node: &NodeId,
    backend: &Arc<dyn AgentBackend>,
    session: &SessionId,
    observer: &Arc<dyn DiagnosticObserver>,
    tracker: &WorkflowCleanupTracker,
) {
    // ENUMERATED BARRIER SITE (preflight). The preflight session is torn down with a cancel that
    // precedes cleanup, so preservation goes ahead of the cancel, not inside the cleanup.
    preserve_checkout_before_signal(backend, node, session, ColdExitV1::Cancellation).await;
    let _ = backend.cancel_observed(session, observer.clone()).await;
    let _ = cleanup_cold_session(
        node,
        backend,
        session,
        observer,
        ColdCleanupAction::Forget,
        tracker,
    )
    .await;
}

enum RenderInput {
    Freeform(String),
    Spec(bridge_core::task_spec::TaskSpec),
    Invalid(String),
}

fn parse_for_render(raw: &str) -> RenderInput {
    use bridge_core::task_spec::{parse, validate, TaskSpecError};

    match parse(raw) {
        Ok(spec) => match validate(&spec) {
            Ok(()) => RenderInput::Spec(spec),
            Err(e) => RenderInput::Invalid(e.to_string()),
        },
        Err(TaskSpecError::NoTaskType) => RenderInput::Freeform(raw.to_string()),
        Err(e) => RenderInput::Invalid(e.to_string()),
    }
}

fn render_vars_for_input(input: &str) -> Result<Vec<(String, String)>, String> {
    match parse_for_render(input) {
        RenderInput::Freeform(raw) => Ok(vec![("input".to_string(), raw)]),
        RenderInput::Spec(spec) => {
            let mut vars = vec![(
                "input".to_string(),
                bridge_core::task_spec::body(&spec).to_string(),
            )];
            let mut task_vars = Vec::new();

            if let Some(schema) = bridge_core::task_spec::schema(&spec.task_type) {
                for section in schema.sections {
                    task_vars.push((
                        format!(
                            "task.{}",
                            bridge_core::task_spec::normalize_field_name(section.name)
                        ),
                        String::new(),
                    ));
                }
            }

            for (name, value) in bridge_core::task_spec::fields(&spec) {
                task_vars.push((format!("task.{name}"), value));
            }

            vars.extend(task_vars);
            Ok(vars)
        }
        RenderInput::Invalid(msg) => Err(msg),
    }
}

/// Render the reserved `{{workflow.costs}}` synth var: a markdown table of each
/// input source's captured usage. Per-field `n/a` when absent.
/// `windowFraction = used/size` as a raw fraction.
pub(crate) fn render_costs_table(rows: &[(String, Option<UsageSnapshot>)]) -> String {
    let mut table = String::from(
        "| source | used | size | windowFraction | cost |\n| --- | --- | --- | --- | --- |\n",
    );
    for (source, usage) in rows {
        let (used, size, window_fraction, cost) = match usage {
            Some(usage) => {
                let used = usage
                    .used
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "n/a".into());
                let size = usage
                    .size
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "n/a".into());
                let window_fraction = match (usage.used, usage.size) {
                    (Some(used), Some(size)) if size > 0 => {
                        format!("{:.4}", used as f64 / size as f64)
                    }
                    _ => "n/a".into(),
                };
                let cost = usage
                    .cost
                    .as_ref()
                    .map(|cost| format!("{} {}", cost.amount, cost.currency))
                    .unwrap_or_else(|| "n/a".into());
                (used, size, window_fraction, cost)
            }
            None => ("n/a".into(), "n/a".into(), "n/a".into(), "n/a".into()),
        };
        table.push_str(&format!(
            "| {source} | {used} | {size} | {window_fraction} | {cost} |\n"
        ));
    }
    table
}

pub(crate) fn render_weights(panel: &Option<crate::graph::PanelConfig>) -> String {
    match panel {
        Some(panel) if !panel.weights.is_empty() => {
            let mut rendered = String::new();
            for (key, value) in &panel.weights {
                rendered.push_str(&format!("- {key}: {value}\n"));
            }
            rendered
        }
        _ => "(no weights configured)".to_string(),
    }
}

pub struct WorkflowExecutor {
    registry: Arc<dyn AgentRegistry>,
    accounting: Option<WorkflowAccountingInvocationV1>,
    local_fallback: Option<Arc<LocalWorkflowFallbackV1>>,
    /// Test-only fault injection for the preflight turn-metadata mint, so the
    /// zero-effects-before-fallible-metadata ordering is behaviorally provable.
    #[cfg(test)]
    preflight_metadata_fault: std::sync::atomic::AtomicBool,
}

/// Typed marker that `run_local_chain` requires: it is minted only when no dispatcher is present. It
/// does not itself enforce exclusion. The dispatcher refusal in `run_node` (`BindUnsupported` when a
/// dispatcher meets frozen authority) is what keeps a retained provider conversation from ever
/// reaching a different agent; this marker makes that precondition explicit at the activation
/// boundary. It has one constructor, and an envelope context identifier is not an input to it.
/// `run_candidate_tracked` does not take the marker: it builds its own executor with no dispatcher
/// and drives `run_cold_node` directly, so it is a cold-only seam that cannot address a retained
/// conversation.
#[derive(Clone, Copy)]
struct ColdOwnershipV1(());

impl ColdOwnershipV1 {
    fn affirm(dispatcher: Option<&Arc<dyn WorkflowNodeDispatcher>>) -> Option<Self> {
        dispatcher.is_none().then_some(Self(()))
    }
}

struct LocalWorkflowFallbackV1 {
    admission: Arc<crate::admission::WorkflowAdmissionV1>,
    admitted: crate::admission::AdmittedWorkflowRunV1,
    store: Arc<dyn TaskStore>,
    task: bridge_core::ids::TaskId,
    entries: Vec<Arc<AgentEntry>>,
    restored: Option<RestoredWorkflowFallbackV1>,
}

struct RestoredWorkflowFallbackV1 {
    pending: std::sync::Mutex<HashMap<NodeId, WorkflowCandidateRunV1>>,
    completed: HashMap<NodeId, CandidateOutputV1>,
}

/// Durable execution boundary for explicitly admitted, cold candidates.
#[doc(hidden)]
pub struct WorkflowCandidateRunV1 {
    store: Arc<dyn TaskStore>,
    task: bridge_core::ids::TaskId,
    node: NodeId,
    pub progress: CandidateProgressV1,
    pub before_poll: Option<PromptDispatchBarrier>,
    routing: Option<FrozenFallbackInvocationV1>,
    position: usize,
    preceding: Option<AccountingFailureV1>,
    retry: bool,
    restored: bool,
    // Set only by a resolution/configuration failure followed by successful
    // preparation settlement. Never inferred from an idle prompt observer.
    substitutable_preparation: Option<BridgeError>,
    cleanup_refused: bool,
    preparation_substituted: bool,
    authority_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    observer_key: Option<String>,
    harvest: Option<NodeHarvestMeta>,
    failure: Option<AccountingFailureV1>,
    effects: Arc<bridge_core::attempt_activity::ReplayEffectRecorderV1>,
    observers: Option<BackendObservers>,
    parts: Option<Vec<Part>>,
    poll_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    observed: Arc<std::sync::atomic::AtomicBool>,
}
impl WorkflowCandidateRunV1 {
    pub fn new(
        store: Arc<dyn TaskStore>,
        task: bridge_core::ids::TaskId,
        node: NodeId,
        routing: FrozenFallbackInvocationV1,
    ) -> Self {
        let progress = routing.progress();
        Self {
            store,
            task,
            node,
            progress,
            routing: Some(routing),
            position: 0,
            preceding: None,
            before_poll: None,
            retry: false,
            restored: false,
            substitutable_preparation: None,
            cleanup_refused: false,
            preparation_substituted: false,
            authority_guard: None,
            observer_key: None,
            harvest: None,
            failure: None,
            observers: None,
            parts: None,
            poll_guard: None,
            effects: Arc::new(bridge_core::attempt_activity::ReplayEffectRecorderV1::default()),
            observed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Restore checked evidence without granting preparation. The cold-node path
    /// still needs an exclusive Preparing CAS before any successor provider work.
    async fn restore(
        store: Arc<dyn TaskStore>,
        task: bridge_core::ids::TaskId,
        node: NodeId,
        routing: FrozenFallbackInvocationV1,
        rehydrate: &impl Fn(&bridge_core::diagnostics::FailureDiagnostic) -> BridgeError,
    ) -> Result<Self, BridgeError> {
        use bridge_core::fallback_runtime::CandidateRecoveryV1;
        let progress = store
            .candidate_progress_v1(&task, &node)
            .await?
            .ok_or(BridgeError::InvalidStateTransition)?;
        let (routing, recovery) = routing.restore(&progress, |candidate| Ok(candidate.clone()))?;
        let CandidateRecoveryV1::Continue {
            preceding_failure, ..
        } = recovery
        else {
            return Err(BridgeError::InvalidStateTransition);
        };
        let position = progress
            .visits
            .last()
            .unwrap()
            .position
            .checked_add(1)
            .ok_or(BridgeError::InvalidStateTransition)?;
        let mut run = Self::new(store, task, node, routing);
        let original = rehydrate(&preceding_failure.diagnostic);
        match &original {
            BridgeError::AgentFailure { diagnostic }
                if diagnostic == &preceding_failure.diagnostic => {}
            _ => return Err(BridgeError::InvalidStateTransition),
        }
        run.preceding = Some(original.into());
        run.progress = progress;
        run.position = position;
        run.restored = true;
        Ok(run)
    }

    fn may_retain_preceding(
        &self,
        failure: &AccountingFailureV1,
        cancel: &CancellationToken,
    ) -> bool {
        !self.restored
            || (self.substitutable_preparation.as_ref() == Some(&failure.original)
                && !self.cleanup_refused
                && failure.persistence.is_none()
                && failure.preparation_exit
                    == bridge_core::translator::AccountingPreparationExitV1::Failed
                && !cancel.is_cancelled()
                && !self.observed.load(std::sync::atomic::Ordering::Acquire)
                && !self.effects.has_effects())
    }

    fn restored_accounting_failure(&self, failure: &AccountingFailureV1) -> bool {
        self.restored
            && (failure.persistence.is_some()
                || (failure.preparation_exit
                    != bridge_core::translator::AccountingPreparationExitV1::Canceled
                    && matches!(
                        failure.original,
                        BridgeError::BudgetRefused { .. } | BridgeError::StoreFailure
                    )))
    }

    /// Direct restored failures keep their own cause; only provider preparation
    /// outcomes may retain the preceding provider rejection.
    fn stop_with_failure(&mut self, mut failure: AccountingFailureV1) -> AccountingFailureV1 {
        if self.restored && matches!(failure.original, BridgeError::StoreFailure) {
            failure.persistence.get_or_insert(failure.original.clone());
        }
        if !self.restored && !self.observed.load(std::sync::atomic::Ordering::Acquire) {
            if let Some(preceding) = self.preceding.take() {
                if matches!(failure.original, BridgeError::StoreFailure) {
                    failure.persistence.get_or_insert(failure.original.clone());
                }
                failure.original = preceding.original;
                failure.persistence = failure.persistence.or(preceding.persistence);
                failure.replay = Default::default();
            }
        }
        self.routing = None;
        failure
    }

    /// The shared transition remains the sole advancement authority. The next
    /// visit is not prepared until its own exclusive durable publication succeeds.
    pub fn transition(
        &mut self,
        mut failure: AccountingFailureV1,
        cancel: &CancellationToken,
        admit: impl FnOnce(&FallbackCandidateV1) -> Result<FallbackCandidateV1, BridgeError>,
    ) -> Result<FallbackCandidateV1, AccountingFailureV1> {
        if self.restored_accounting_failure(&failure) {
            return Err(self.stop_with_failure(failure));
        }
        if self
            .progress
            .visits
            .last()
            .is_none_or(|visit| !visit.phase.dispatched())
        {
            // Same-candidate retries use the current setup failure. Once that
            // allowance ends, retain the preceding provider diagnosis without
            // letting it authorize a successor past an unpolled visit.
            if self.may_retain_preceding(&failure, cancel) {
                if let Some(preceding) = self.preceding.take() {
                    failure.original = preceding.original;
                    failure.persistence = failure.persistence.or(preceding.persistence);
                    failure.replay = Default::default();
                }
            }
            return Err(failure);
        }
        let routing = self.routing.take().ok_or_else(|| failure.clone())?;
        let (routing, candidate) =
            routing.transition(failure.clone(), cancel.is_cancelled(), admit)?;
        self.routing = Some(routing);
        self.preceding = Some(failure);
        self.position += 1;
        Ok(candidate)
    }

    async fn publish(&mut self, next: CandidateProgressV1) -> Result<(), BridgeError> {
        self.store
            .put_candidate_progress_v1(&self.task, &self.node, Some(&self.progress), &next)
            .await?;
        self.progress = next;
        Ok(())
    }
}

struct CandidateDiagnosticFactory(Arc<dyn DiagnosticObserver>);
impl DiagnosticObserverFactory for CandidateDiagnosticFactory {
    fn make(&self, _: &NodeId, _: u32) -> Arc<dyn DiagnosticObserver> {
        self.0.clone()
    }
}

// Routing observes the same activity that the ordinary persisted telemetry receives.
struct CandidateActivityV1 {
    ordinary: Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
    effects: Arc<bridge_core::attempt_activity::ReplayEffectRecorderV1>,
}
impl bridge_core::attempt_activity::AttemptRecorder for CandidateActivityV1 {
    fn record(
        &self,
        phase: AttemptPhase,
        reason: ActivityReason,
        advance: u64,
    ) -> Option<AttemptActivity> {
        self.effects.record(phase, reason, advance);
        self.ordinary.record(phase, reason, advance)
    }
    fn tally(&self) -> Option<bridge_core::attempt_activity::ActivityTally> {
        self.ordinary.tally()
    }
    fn mark_overflowed(&self) {
        self.ordinary.mark_overflowed();
    }
}

// Prompt-only view: lifecycle operations stay with the exact bound backend and lease.
struct CandidatePollV1 {
    backend: Arc<dyn AgentBackend>,
    observed: Arc<std::sync::atomic::AtomicBool>,
    cancel: CancellationToken,
    scope: Arc<dyn Fn() -> bool + Send + Sync>,
    first_poll: Arc<tokio::sync::Mutex<()>>,
}
#[async_trait::async_trait]
impl AgentBackend for CandidatePollV1 {
    async fn prompt(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        let _ = (session, parts);
        Err(BridgeError::InvalidStateTransition)
    }
    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        bridge_core::provider_poll::poll_provider_v1(
            self.backend
                .prompt_with_observers(session, parts, observers),
            &self.observed,
            || {
                let permit = self
                    .first_poll
                    .clone()
                    .try_lock_owned()
                    .map_err(|_| BridgeError::SessionExpired)?;
                if !(self.scope)() {
                    return Err(BridgeError::ConfigMismatch {
                        field: "fallback_scope",
                    });
                }
                // Scope validation may block synchronously. Linearize cancellation
                // with the first-poll permit only after that validation finishes.
                if self.cancel.is_cancelled() {
                    return Err(BridgeError::SessionExpired);
                }
                Ok(permit)
            },
            || {},
        )
        .await
    }
    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
        self.backend.cancel(session).await
    }
    fn session_catalog(&self, session: &SessionId) -> Option<bridge_core::catalog::AgentCaps> {
        self.backend.session_catalog(session)
    }
}

struct FrozenBoundEntryUse {
    bound: BoundEntryUseV1,
    provider_effect: Arc<BoundProviderEffectV1>,
    config: EffectiveConfig,
}

// Compare the declaration with the exact entry and effective cwd already bound
// to this admission, before accounting, resolution or configuration can escape.
fn candidate_matches_admission(
    candidate: &FallbackCandidateV1,
    frozen: &FrozenBoundEntryUse,
) -> bool {
    use bridge_core::domain::{AgentKind, EgressPolicy, MountAccess};
    use bridge_core::mcp::{McpDelivery, McpEnvValueSourceV1};
    use bridge_core::routing::{CandidatePostureV1, McpPostureV1, SandboxPostureV1};
    let entry = &frozen.bound.entry;
    let posture = CandidatePostureV1 {
        kind: match entry.kind {
            AgentKind::Acp => "acp",
            AgentKind::Api => "api",
            AgentKind::ContainerRw => "container_rw",
        }
        .into(),
        sandbox: entry.sandbox.as_ref().map(|sandbox| {
            let (egress, network, proxy, no_proxy) = match &sandbox.egress {
                EgressPolicy::Open => ("open", None, None, None),
                EgressPolicy::Locked {
                    network,
                    proxy,
                    no_proxy,
                } => (
                    "locked",
                    Some(network.clone()),
                    Some(proxy.clone()),
                    no_proxy.clone(),
                ),
            };
            SandboxPostureV1 {
                runtime: sandbox.runtime().into(),
                image: sandbox.image.clone(),
                mount: sandbox.mount.clone(),
                access: match sandbox.access {
                    MountAccess::Ro => "ro",
                    MountAccess::Rw => "rw",
                }
                .into(),
                egress: egress.into(),
                network,
                proxy,
                no_proxy,
                volumes: sandbox.volumes.clone(),
            }
        }),
        cwd: entry.cwd.clone().unwrap_or_else(|| ".".into()),
        session_cwd: frozen
            .provider_effect
            .frozen()
            .effect
            .effective_session_cwd
            .as_str()
            .into(),
        cmd: entry.cmd.clone(),
        args: entry.args.clone(),
        mode: frozen.config.mode.clone(),
        mcp_delivery: match entry.mcp_delivery {
            McpDelivery::Acp => "acp",
            McpDelivery::CodexNative => "codex_native",
            McpDelivery::KiroNative => "kiro_native",
        }
        .into(),
        mcp: entry
            .mcp
            .iter()
            .map(|server| McpPostureV1 {
                name: server.name.clone(),
                command: server.command.clone(),
                args: server.args.clone(),
                env: server
                    .env
                    .iter()
                    .map(|(name, source)| {
                        let (literal, variable) = match source {
                            McpEnvValueSourceV1::PublicLiteral(value) => {
                                (Some(value.clone()), None)
                            }
                            McpEnvValueSourceV1::SecretFromEnv { variable, .. } => {
                                (None, Some(variable.clone()))
                            }
                        };
                        (name.clone(), literal, variable)
                    })
                    .collect(),
            })
            .collect(),
    };
    candidate.agent == entry.id
        && frozen.config.model.as_ref() == Some(&candidate.model)
        && candidate.posture == posture
}

struct FrozenAttemptUse {
    frozen: FrozenBoundEntryUse,
    backend: Arc<dyn AgentBackend>,
}

enum WorkflowAttemptUse {
    Legacy {
        resolved: Resolved,
        config: EffectiveConfig,
        bound: Option<Arc<BoundEntryUseV1>>,
    },
    Bound(FrozenAttemptUse),
}

impl WorkflowAttemptUse {
    fn selection(&self) -> (&AgentId, &EffectiveConfig) {
        let agent = match self {
            Self::Legacy { resolved, .. } => &resolved.entry.id,
            Self::Bound(bound) => &bound.frozen.bound.entry.id,
        };
        (agent, self.config())
    }

    fn backend(&self) -> &Arc<dyn AgentBackend> {
        match self {
            Self::Legacy { resolved, .. } => &resolved.backend,
            Self::Bound(bound) => &bound.backend,
        }
    }

    fn config(&self) -> &EffectiveConfig {
        match self {
            Self::Legacy { config, .. } => config,
            Self::Bound(bound) => &bound.frozen.config,
        }
    }

    async fn configure_session(
        &self,
        session: &SessionId,
        legacy_cwd: Option<SessionCwd>,
    ) -> Result<(), BridgeError> {
        match self {
            Self::Legacy {
                resolved, config, ..
            } => {
                resolved
                    .backend
                    .configure_session(
                        session,
                        &SessionSpec {
                            config: config.clone(),
                            cwd: legacy_cwd,
                        },
                    )
                    .await
            }
            Self::Bound(bound) => {
                bound
                    .backend
                    .configure_bound_session(
                        session,
                        &BoundSessionSpecV1::new(
                            bound.frozen.config.clone(),
                            bound.frozen.provider_effect.clone(),
                        ),
                    )
                    .await
            }
        }
    }

    fn into_retry_invalidation(self, agent: &bridge_core::ids::AgentId) -> RetryInvalidation {
        match self {
            Self::Legacy {
                bound: Some(bound), ..
            } => RetryInvalidation::LegacyBound(bound),
            Self::Legacy { bound: None, .. } => RetryInvalidation::Legacy(agent.clone()),
            Self::Bound(bound) => bound.frozen.into_retry_invalidation(),
        }
    }
}

enum RetryInvalidation {
    Legacy(bridge_core::ids::AgentId),
    LegacyBound(Arc<BoundEntryUseV1>),
    Bound {
        bound: BoundEntryUseV1,
        effect_digest: Sha256HexV1,
    },
}

impl FrozenBoundEntryUse {
    fn into_retry_invalidation(self) -> RetryInvalidation {
        RetryInvalidation::Bound {
            effect_digest: self.provider_effect.frozen().effect.effect_digest.clone(),
            bound: self.bound,
        }
    }
}

impl RetryInvalidation {
    async fn apply(self, registry: &dyn AgentRegistry) {
        match self {
            Self::Legacy(agent) => registry.invalidate(&agent).await,
            Self::LegacyBound(bound) => registry.invalidate_bound_entry(&bound).await,
            Self::Bound {
                bound,
                effect_digest,
            } => registry.invalidate_bound(&bound, &effect_digest).await,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowOutcome {
    Completed,
    CompletedDegraded,
    Failed,
    Canceled,
}

#[derive(Clone, Debug)]
pub struct StructuredNodeSeedV1 {
    pub output: String,
    pub ok: bool,
    pub usage: Option<UsageSnapshot>,
    pub terminal: NodeTerminalV1,
}

#[derive(Clone, Debug, Default)]
pub struct StructuredWorkflowSeedV1 {
    pub nodes: BTreeMap<NodeId, StructuredNodeSeedV1>,
    pub policy_trigger: Option<PolicyTriggerV1>,
}

impl WorkflowOutcome {
    #[must_use]
    pub const fn durable(&self) -> bridge_core::execution_policy::WorkflowDurableOutcomeV1 {
        use bridge_core::execution_policy::WorkflowDurableOutcomeV1 as Durable;
        match self {
            Self::Completed => Durable::Completed,
            Self::CompletedDegraded => Durable::CompletedDegraded,
            Self::Failed => Durable::Failed,
            Self::Canceled => Durable::Canceled,
        }
    }
}

#[derive(Debug, Clone)]
pub enum WorkflowEvent {
    NodeStarted {
        node: NodeId,
        selection: Option<EffectiveConfig>,
    },
    NodeFinished {
        node: NodeId,
        ok: bool,
        output: String,
        usage: Option<bridge_core::orch::UsageSnapshot>,
        terminal_json: Option<String>,
        policy_trigger_json: Option<String>,
        policy_trigger_barrier_result: Option<PolicyTriggerBarrierResultV1>,
    },
    CleanupObserved {
        disposition: WorkflowCleanupDisposition,
        duration_ms: u64,
    },
    Terminal {
        outcome: WorkflowOutcome,
        output: String,
    },
}

pub type WorkflowStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<WorkflowEvent, BridgeError>> + Send>>;

/// Typed workflow failures for owners that must settle before final projection.
pub type WorkflowAccountingStreamV1 = std::pin::Pin<
    Box<dyn futures::Stream<Item = Result<WorkflowEvent, AccountingFailureV1>> + Send>,
>;

/// The liveness request every workflow turn stages (preflight, warm and cold). The silence
/// cutoff is the run's frozen one: `None` is off, `AgentDefault` inherits the node agent's
/// `[agents.liveness]` (else 30 minutes), `Activity` is that duration. A turn with no frozen
/// controls (the unbound route) keeps no silence cutoff, as before. The turn work cutoff is off:
/// the workflow-wide cutoff is the backstop.
fn workflow_turn_liveness_v1(
    controls: Option<&ep::FrozenWorkflowControlsV1>,
) -> TurnLivenessRequestV1 {
    let silence = match controls.map(|controls| controls.profile.silence_cutoff) {
        None | Some(ep::SilenceCutoffV1::None) => TurnLivenessValueV1::Off,
        Some(ep::SilenceCutoffV1::AgentDefault) => TurnLivenessValueV1::Inherit,
        Some(ep::SilenceCutoffV1::Activity { silence_ms }) => TurnLivenessValueV1::Ms(silence_ms),
    };
    TurnLivenessRequestV1 {
        silence,
        work_cutoff: TurnLivenessValueV1::Off,
        ..TurnLivenessRequestV1::default()
    }
}

/// [`workflow_turn_liveness_v1`] for a turn of the run `ctx` describes: registered on the
/// heartbeat board under the run's observer key.
fn observed_workflow_turn_liveness_v1(
    controls: Option<&ep::FrozenWorkflowControlsV1>,
    ctx: &WorkflowRunContext,
) -> TurnLivenessRequestV1 {
    TurnLivenessRequestV1 {
        observer_key: ctx.observer_key.clone(),
        ..workflow_turn_liveness_v1(controls)
    }
}

#[allow(clippy::too_many_arguments)]
fn node_turn_context(
    wf_id: &str,
    node: &WorkflowNode,
    run_id: &str,
    ctx: &WorkflowRunContext,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    attempt: u32,
) -> Result<TurnContext, BridgeError> {
    Ok(TurnContext {
        turn_id: bridge_core::attestation::generate_turn_id()?,
        session_id: bridge_core::ids::ContextId::parse(run_id).unwrap_or_else(|_| {
            bridge_core::ids::ContextId::parse("workflow-fallback").expect("fallback is valid")
        }),
        task_id: ctx.task_id.clone(),
        workflow: Some(wf_id.to_string()),
        node: Some(node.id.as_str().to_string()),
        attempt,
        agent: node.agent.as_str().to_string(),
        model,
        effort,
        mode,
        prompt_id: ctx.prompt_id.clone(),
        traceparent: ctx.parent_traceparent.clone(),
    })
}

fn start_node_observation(
    wf_id: &str,
    node: &WorkflowNode,
    run_id: &str,
    ctx: &WorkflowRunContext,
) -> Result<TurnContext, BridgeError> {
    let context = node_turn_context(wf_id, node, run_id, ctx, None, None, None, 0)?;
    ctx.observer
        .record(&ObsEvent::NodeStarted { ctx: &context });
    Ok(context)
}

/// Preparation settlement never replaces routing evidence with a store error.
async fn settle_accounting_preparation(
    prepared: &mut Option<PreparedAccountingTurnV1>,
    original: BridgeError,
) -> Result<(), AccountingFailureV1> {
    let failure = AccountingFailureV1::from(original)
        .settle(prepared.take())
        .await;
    if failure.persistence.is_some()
        || matches!(failure.original, BridgeError::BudgetRefused { .. })
    {
        Err(failure)
    } else {
        Ok(())
    }
}

// Observe raw provider EOF before capture adds MissingTerminal. This prompt-only
// view is never placed in the registry or used for session lifecycle operations.
struct WorkflowEofObserver {
    backend: Arc<dyn AgentBackend>,
    eof: Arc<std::sync::atomic::AtomicBool>,
}
impl WorkflowEofObserver {
    // Capture-generated MissingTerminal represents raw EOF; native errors stay intact.
    fn without_capture_eof(
        &self,
        stream: bridge_core::ports::BackendStream,
    ) -> bridge_core::ports::BackendStream {
        let eof = self.eof.clone();
        Box::pin(stream.take_while(move |item| {
            std::future::ready(
                !(matches!(item, Err(BridgeError::MissingTerminal))
                    && eof.load(std::sync::atomic::Ordering::SeqCst)),
            )
        }))
    }

    fn observe(
        &self,
        mut stream: bridge_core::ports::BackendStream,
    ) -> bridge_core::ports::BackendStream {
        let eof = self.eof.clone();
        Box::pin(futures::stream::poll_fn(move |cx| {
            let item = stream.as_mut().poll_next(cx);
            if matches!(item, std::task::Poll::Ready(None)) {
                eof.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            item
        }))
    }
}
#[async_trait::async_trait]
impl AgentBackend for WorkflowEofObserver {
    async fn prompt(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        Ok(self.observe(self.backend.prompt(session, parts).await?))
    }
    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        Ok(self.observe(
            self.backend
                .prompt_with_observers(session, parts, observers)
                .await?,
        ))
    }
    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
        self.backend.cancel(session).await
    }
    fn session_catalog(&self, session: &SessionId) -> Option<bridge_core::catalog::AgentCaps> {
        self.backend.session_catalog(session)
    }
}

fn accounting_selection_matches(
    prepared: &Option<PreparedAccountingTurnV1>,
    selection: Option<(&AgentId, &EffectiveConfig)>,
) -> bool {
    prepared.as_ref().is_none_or(|prepared| {
        selection.is_some_and(|(agent, config)| {
            prepared.attribution().agent == agent.as_str()
                && prepared.matches_config(
                    &config.model,
                    &config
                        .effort
                        .map(|effort| format!("{effort:?}").to_ascii_lowercase()),
                    &config.mode,
                )
        })
    })
}

async fn prompt_accounted_turn(
    backend: &Arc<dyn AgentBackend>,
    prepared: &mut Option<PreparedAccountingTurnV1>,
    selection: Option<(&AgentId, &EffectiveConfig)>,
    session: &SessionId,
    parts: Vec<Part>,
    observers: BackendObservers,
) -> Result<bridge_core::ports::BackendStream, BridgeError> {
    if !accounting_selection_matches(prepared, selection) {
        return Err(BridgeError::ConfigMismatch {
            field: "accounting_selection",
        });
    }
    match prepared.take() {
        Some(prepared) => {
            prompt_prepared_workflow_turn(
                backend,
                prepared,
                session,
                parts,
                observers,
                |accounted, session, parts, prepared, observers| async move {
                    accounted
                        .prompt_accounted_v1(
                            &session,
                            parts,
                            prepared.into_attempt(),
                            Some(observers),
                        )
                        .await
                },
            )
            .await
        }
        None => {
            backend
                .prompt_with_observers(session, parts, observers)
                .await
        }
    }
}

// One accounted prompt/EOF boundary. The dispatch closure preserves each port's
// error type: candidate composite failures never pass through a legacy projection.
async fn prompt_prepared_workflow_turn<E, F, Fut>(
    backend: &Arc<dyn AgentBackend>,
    prepared: PreparedAccountingTurnV1,
    session: &SessionId,
    parts: Vec<Part>,
    observers: BackendObservers,
    dispatch: F,
) -> Result<bridge_core::ports::BackendStream, E>
where
    F: FnOnce(
        bridge_core::accounting_backend::AccountingBackendV1,
        SessionId,
        Vec<Part>,
        PreparedAccountingTurnV1,
        BackendObservers,
    ) -> Fut,
    Fut: Future<Output = Result<bridge_core::ports::BackendStream, E>>,
{
    let eof = Arc::new(WorkflowEofObserver {
        backend: backend.clone(),
        eof: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let accounted = bridge_core::accounting_backend::AccountingBackendV1::new(eof.clone());
    let stream = dispatch(accounted, session.clone(), parts, prepared, observers).await?;
    Ok(eof.without_capture_eof(stream))
}

impl WorkflowExecutor {
    pub(crate) fn candidate_is_admitted(
        &self,
        admitted: &crate::admission::AdmittedWorkflowRunV1,
        node: &WorkflowNode,
        candidate: &FallbackCandidateV1,
    ) -> bool {
        let authority = FrozenWorkflowAuthority {
            run_spec: admitted.run_spec.clone(),
            provider_effect_key: admitted.provider_effect_key.clone(),
            r2f1b: admitted.r2f1b.clone(),
        };
        self.bind_frozen_entry(
            &authority,
            node,
            FrozenProviderLogicalSessionV1::Execute {
                candidate_ordinal: 0,
            },
        )
        .is_ok_and(|bound| candidate_matches_admission(candidate, &bound))
    }

    pub fn new(registry: Arc<dyn AgentRegistry>) -> Self {
        Self {
            registry,
            accounting: None,
            local_fallback: None,
            #[cfg(test)]
            preflight_metadata_fault: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Enable cold fallback only on the fresh local composition surface.
    pub fn with_local_fallback(
        mut self,
        admission: Arc<crate::admission::WorkflowAdmissionV1>,
        admitted: crate::admission::AdmittedWorkflowRunV1,
        store: Arc<dyn TaskStore>,
        task: bridge_core::ids::TaskId,
    ) -> Self {
        let entries = admitted
            .run_spec
            .fallback_chains
            .iter()
            .flat_map(|nodes| nodes.values())
            .flatten()
            .flat_map(|chain| std::iter::once(&chain.source).chain(&chain.steps))
            .filter_map(|candidate| self.registry.entry_snapshot(&candidate.agent))
            .collect();
        self.local_fallback = Some(Arc::new(LocalWorkflowFallbackV1 {
            admission,
            admitted,
            store,
            task,
            entries,
            restored: None,
        }));
        self
    }

    /// Continuation composition for checked recovery consumers. Requires an
    /// already claimed resumed accounting owner;
    /// fresh local and served admission remain separate and unchanged. The caller
    /// rehydrates the retained error; its diagnostic must exactly match checked
    /// evidence. This seam cannot mint a new provider diagnosis.
    #[doc(hidden)]
    pub async fn with_restored_fallback_v1(
        &self,
        admission: Arc<crate::admission::WorkflowAdmissionV1>,
        admitted: crate::admission::AdmittedWorkflowRunV1,
        store: Arc<dyn TaskStore>,
        task: bridge_core::ids::TaskId,
        accounting: &WorkflowAccountingInvocationV1,
        rehydrate: impl Fn(&bridge_core::diagnostics::FailureDiagnostic) -> BridgeError,
    ) -> Result<Self, BridgeError> {
        accounting
            .validate_resumed_owner(store.as_ref(), &task, &admitted.run_spec)
            .await?;
        let chains = admitted
            .run_spec
            .fallback_chains
            .as_ref()
            .filter(|nodes| !nodes.is_empty())
            .ok_or(BridgeError::InvalidStateTransition)?;
        let mut restored = HashMap::new();
        let mut completed = HashMap::new();
        for (node, chains) in chains {
            let source = chains
                .first()
                .ok_or(BridgeError::InvalidStateTransition)?
                .source
                .clone();
            let graph_node = admitted
                .run_spec
                .graph
                .nodes
                .iter()
                .find(|n| &n.id == node)
                .ok_or(BridgeError::InvalidStateTransition)?;
            if !self.candidate_is_admitted(&admitted, graph_node, &source) {
                return Err(BridgeError::InvalidStateTransition);
            }
            let routing = FrozenFallbackInvocationV1::freeze(chains.clone(), source)
                .ok_or(BridgeError::InvalidStateTransition)?;
            let progress = store
                .candidate_progress_v1(&task, node)
                .await?
                .ok_or(BridgeError::InvalidStateTransition)?;
            let (routing, recovery) =
                routing.restore(&progress, |candidate| Ok(candidate.clone()))?;
            if let bridge_core::fallback_runtime::CandidateRecoveryV1::Completed(output) = recovery
            {
                completed.insert(node.clone(), output);
                continue;
            }
            restored.insert(
                node.clone(),
                WorkflowCandidateRunV1::restore(
                    store.clone(),
                    task.clone(),
                    node.clone(),
                    routing,
                    &rehydrate,
                )
                .await?,
            );
        }
        let mut executor =
            Self::new(self.registry.clone()).with_local_fallback(admission, admitted, store, task);
        // This newly constructed Arc has no other owners yet.
        Arc::get_mut(executor.local_fallback.as_mut().unwrap())
            .unwrap()
            .restored = Some(RestoredWorkflowFallbackV1 {
            pending: std::sync::Mutex::new(restored),
            completed,
        });
        Ok(executor)
    }

    /// Execute exactly one durable candidate through frozen admission.
    #[doc(hidden)]
    pub async fn run_durable_candidate_v1(
        &self,
        run: &mut WorkflowCandidateRunV1,
        accounting: &WorkflowAccountingInvocationV1,
        admitted: &crate::admission::AdmittedWorkflowRunV1,
        parts: Vec<Part>,
        cancel: &CancellationToken,
        observers: BackendObservers,
    ) -> Result<CandidateOutputV1, AccountingFailureV1> {
        self.run_candidate_tracked(
            run,
            accounting,
            admitted,
            parts,
            cancel,
            observers,
            &WorkflowCleanupTracker::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_candidate_tracked(
        &self,
        run: &mut WorkflowCandidateRunV1,
        accounting: &WorkflowAccountingInvocationV1,
        admitted: &crate::admission::AdmittedWorkflowRunV1,
        parts: Vec<Part>,
        cancel: &CancellationToken,
        observers: BackendObservers,
        cleanup_tracker: &WorkflowCleanupTracker,
    ) -> Result<CandidateOutputV1, AccountingFailureV1> {
        admitted
            .run_spec
            .validate()
            .map_err(|_| BridgeError::InvalidStateTransition)?;
        let mut node = admitted
            .run_spec
            .graph
            .nodes
            .iter()
            .find(|node| node.id == run.node)
            .ok_or(BridgeError::InvalidStateTransition)?
            .clone();
        // This boundary executes one visit. The local node driver owns the node-wide E6 budget.
        node.retry = None;
        let authority = FrozenWorkflowAuthority {
            run_spec: admitted.run_spec.clone(),
            provider_effect_key: admitted.provider_effect_key.clone(),
            r2f1b: admitted.r2f1b.clone(),
        };
        let executor = WorkflowExecutor {
            registry: self.registry.clone(),
            accounting: Some(accounting.clone()),
            local_fallback: None,
            #[cfg(test)]
            preflight_metadata_fault: std::sync::atomic::AtomicBool::new(false),
        };
        let ctx = WorkflowRunContext {
            observer_key: run.observer_key.clone(),
            session_cwd: admitted.run_spec.requested_session_cwd.clone(),
            ..Default::default()
        };
        let factory: Arc<dyn DiagnosticObserverFactory> =
            Arc::new(CandidateDiagnosticFactory(observers.diagnostic.clone()));
        run.observers = Some(observers);
        run.parts = Some(parts);
        let candidate_run_id = run.task.as_str().to_owned();
        let result = executor
            .run_cold_node(
                admitted.run_spec.graph.id.as_str(),
                &node,
                String::new(),
                &candidate_run_id,
                cancel,
                &ctx,
                &factory,
                &None,
                cleanup_tracker,
                &Arc::new(tokio::sync::Mutex::new(HashMap::new())),
                Some(&authority),
                None,
                None,
                Some(run),
            )
            .await;
        let mut output = match result {
            Ok(output) => output,
            Err(failure) => return Err(run.stop_with_failure(failure)),
        };
        run.harvest = Some(output.harvest.clone());
        if output.ok {
            let text = if output.harvest.mode == HarvestSanitizationMode::Off {
                output.text
            } else {
                let harvest = &output.harvest;
                commit_harvested_completion(
                    &harvest.context,
                    harvest.mode,
                    &harvest.capability,
                    &harvest.producer_id,
                    harvest.origin,
                    output.text,
                    harvest.status.clone(),
                    run.store.as_ref(),
                )
                .await
                .map_err(|error| AccountingFailureV1::from(BridgeError::from(error)))?
                .effective_body
            };
            let completed = CandidateOutputV1 {
                output: text,
                ok: true,
                usage: output.usage,
            };
            if let Some(completion) = output.candidate_completion.take() {
                run.progress = completion
                    .publish(completed.clone(), None, None)
                    .await
                    .map_err(|error| AccountingFailureV1 {
                        persistence: Some(error.clone()),
                        ..error.into()
                    })?;
            }
            Ok(completed)
        } else {
            let mut failure = run.failure.take().unwrap_or_else(|| {
                let error = output.primary_error.unwrap_or(BridgeError::SessionExpired);
                if run.observed.load(std::sync::atomic::Ordering::Acquire) {
                    error.into()
                } else {
                    AccountingFailureV1::before_prompt(error)
                }
            });
            if cancel.is_cancelled() {
                failure.preparation_exit =
                    bridge_core::translator::AccountingPreparationExitV1::Canceled;
            }
            if run.may_retain_preceding(&failure, cancel)
                && !run.restored_accounting_failure(&failure)
                && !run.observed.load(std::sync::atomic::Ordering::Acquire)
                && !failure.original.is_transient()
            {
                run.routing = None;
                if let Some(preceding) = run.preceding.take() {
                    failure.original = preceding.original;
                    failure.persistence = failure.persistence.or(preceding.persistence);
                    failure.replay = Default::default();
                }
            }
            if failure.persistence.is_some() || cancel.is_cancelled() {
                run.routing = None;
            }
            Err(failure)
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn prompt_candidate_turn(
        &self,
        run: &mut WorkflowCandidateRunV1,
        backend: &Arc<dyn AgentBackend>,
        prepared: &mut Option<PreparedAccountingTurnV1>,
        session: &SessionId,
        parts: Vec<Part>,
        observers: BackendObservers,
        cancel: &CancellationToken,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        use bridge_core::task_store::CandidatePhaseV1;
        let persistence = |error: BridgeError| AccountingFailureV1 {
            persistence: Some(error.clone()),
            ..error.into()
        };
        let result: Result<_, AccountingFailureV1> = async {
            let mut next = run.progress.clone();
            next.visits
                .last_mut()
                .ok_or(BridgeError::InvalidStateTransition)?
                .phase = CandidatePhaseV1::Prepared;
            run.publish(next).await.map_err(persistence)?;
            let mut next = run.progress.clone();
            next.visits.last_mut().unwrap().phase = CandidatePhaseV1::PollFenced;
            run.publish(next).await.map_err(persistence)?;
            if let Some(barrier) = &run.before_poll {
                barrier().await;
            }
            let guard = run.authority_guard.clone();
            let poll_guard = run.poll_guard.clone();
            let scope = run
                .routing
                .as_ref()
                .ok_or(BridgeError::InvalidStateTransition)?
                .scope_guard();
            let backend = Arc::new(CandidatePollV1 {
                backend: backend.clone(),
                observed: run.observed.clone(),
                cancel: cancel.clone(),
                scope: Arc::new(move || {
                    scope()
                        && guard.as_ref().is_none_or(|guard| guard())
                        && poll_guard.as_ref().is_none_or(|guard| guard())
                }),
                first_poll: Arc::new(tokio::sync::Mutex::new(())),
            });
            let backend: Arc<dyn AgentBackend> = backend;
            let observed = run.observed.clone();
            let opened = prompt_prepared_workflow_turn(
                &backend,
                prepared.take().ok_or(BridgeError::InvalidStateTransition)?,
                session,
                parts,
                observers,
                move |accounted, session, parts, prepared, observers| async move {
                    accounted
                        .prompt_prepared_v1(
                            &session,
                            parts,
                            prepared.with_provider_poll(observed).into_attempt(),
                            Some(observers),
                        )
                        .await
                },
            )
            .await
            .map_err(|mut failure| {
                // Ungoverned accounting admission and the pre-poll usage update
                // report StoreFailure before the provider fence is reached.
                // Keep it dominant over any preceding dispatched rejection.
                if !run.observed.load(std::sync::atomic::Ordering::Acquire)
                    && matches!(failure.original, BridgeError::StoreFailure)
                    && failure.persistence.is_none()
                {
                    failure.persistence = Some(failure.original.clone());
                }
                failure
            });
            // The accounting backend can fail admission or its pre-poll write
            // after consuming the envelope. This exact boundary still proves
            // non-dispatch; settle its reserved row without changing attribution.
            let opened = match opened {
                Err(mut failure)
                    if run.restored
                        && !run.observed.load(std::sync::atomic::Ordering::Acquire)
                        && failure.persistence.is_some()
                        && failure.replay.prompt_acceptance
                            == bridge_core::routing::ExclusionEvidenceV1::Unknown =>
                {
                    if let Err(error) = run
                        .store
                        .update_usage_attempt_v1(
                            &run.progress.visits.last().unwrap().accounting_id,
                            false,
                            None,
                            true,
                        )
                        .await
                    {
                        failure.persistence.get_or_insert(error);
                    }
                    Err(failure)
                }
                other => other,
            };
            if run.observed.load(std::sync::atomic::Ordering::Acquire) {
                let mut next = run.progress.clone();
                next.visits.last_mut().unwrap().phase = CandidatePhaseV1::Polled;
                if let Err(error) = run.publish(next).await {
                    let mut failure = opened.err().unwrap_or_else(|| error.clone().into());
                    failure.persistence = Some(error);
                    return Err(failure);
                }
            }
            opened
        }
        .await;
        result.map_err(|failure| {
            // Keep the composite authoritative until attempt settlement. Only
            // its provider cause feeds the ordinary retry/output classifier.
            let original = failure.original.clone();
            run.failure = Some(failure);
            original
        })
    }

    async fn publish_candidate_failure(
        &self,
        run: &mut WorkflowCandidateRunV1,
        failure: &mut AccountingFailureV1,
        cancel: &CancellationToken,
    ) {
        use bridge_core::task_store::CandidateRejectionV1;
        let Some(visit) = run.progress.visits.last() else {
            return;
        };
        // A successful cleanup can finalize a safely rejected prompt's accounting
        // row; an interrupted or accepted prompt remains conservatively pending.
        if !cancel.is_cancelled()
            && failure.persistence.is_none()
            && failure.replay.cleanup_completed
            && failure.replay.prompt_acceptance
                == bridge_core::routing::ExclusionEvidenceV1::Excluded
        {
            if let Err(error) = run
                .store
                .update_usage_attempt_v1(
                    &visit.accounting_id,
                    run.observed.load(std::sync::atomic::Ordering::Acquire),
                    None,
                    true,
                )
                .await
            {
                failure.persistence = Some(error);
            }
        }
        let diagnostic = match &failure.original {
            BridgeError::AgentFailure { diagnostic } => Some((**diagnostic).clone()),
            error if error.is_transient() => serde_json::from_value(serde_json::json!({
                "schema_version":1, "failed_phase":"prompt_start", "class":"unknown",
                "disposition":"fatal", "code":"workflow.transient", "summary":"unclassified transient execution failure",
                "causes":[], "stderr_observed":false, "stderr_line_count":0,
                "prompt_may_have_been_accepted":true
            })).ok(),
            _ => None,
        };
        if let Some(diagnostic) = diagnostic {
            let mut next = run.progress.clone();
            next.visits.last_mut().unwrap().rejection = Some(CandidateRejectionV1 {
                diagnostic: Box::new(diagnostic),
                non_acceptance: failure.replay.prompt_acceptance
                    == bridge_core::routing::ExclusionEvidenceV1::Excluded,
                no_effects: failure.replay.effects
                    == bridge_core::routing::ExclusionEvidenceV1::Excluded,
                cleanup_complete: failure.replay.cleanup_completed,
                persistence_error: failure
                    .persistence
                    .as_ref()
                    .map(|_| ep::BoundedReasonV1::parse("candidate persistence failed").unwrap()),
                canceled: cancel.is_cancelled(),
            });
            if let Err(error) = run.publish(next).await {
                failure.persistence = Some(error);
            }
        }
    }

    async fn prepare_accounting(
        &self,
        node: &WorkflowNode,
        kind: &str,
        config: &EffectiveConfig,
    ) -> Result<Option<PreparedAccountingTurnV1>, AccountingFailureV1> {
        self.prepare_accounting_with_billing(node, kind, config, None)
            .await
    }

    async fn prepare_accounting_with_billing(
        &self,
        node: &WorkflowNode,
        kind: &str,
        config: &EffectiveConfig,
        billing: Option<&bridge_core::accounting::BillingSnapshotV1>,
    ) -> Result<Option<PreparedAccountingTurnV1>, AccountingFailureV1> {
        match &self.accounting {
            Some(invocation) => Ok(Some(
                invocation
                    .select_with_billing(&node.id, &node.agent, kind, config, billing.cloned())?
                    .prepare()
                    .await?,
            )),
            None => Ok(None),
        }
    }

    /// Configuration intent only; backend capability resolution happens at session mint.
    fn configured_node_selection(
        &self,
        node: &WorkflowNode,
        authority: Option<&FrozenWorkflowAuthority>,
    ) -> Option<EffectiveConfig> {
        if let Some(authority) = authority {
            authority
                .node_identity(node)
                .ok()
                .map(|identity| EffectiveConfig {
                    model: identity.selection.effective_model.clone(),
                    effort: identity.selection.effective_effort,
                    mode: identity.selection.effective_mode.clone(),
                })
        } else {
            self.registry
                .entry_snapshot(&node.agent)
                .map(|entry| node.effective_config(&entry))
        }
    }

    fn bind_frozen_entry(
        &self,
        authority: &FrozenWorkflowAuthority,
        node: &WorkflowNode,
        logical_session: FrozenProviderLogicalSessionV1,
    ) -> Result<FrozenBoundEntryUse, BridgeError> {
        let identity = authority.node_identity(node)?;
        let persisted = identity
            .provider_attempts
            .iter()
            .find(|attempt| attempt.logical_session == logical_session)
            .ok_or_else(|| BridgeError::ConfigInvalid {
                reason: "frozen provider logical session is outside the admitted matrix".into(),
            })?;
        let bound = self
            .registry
            .bind_entry_use(&node.agent)
            .ok_or(BridgeError::BindUnsupported)?;
        let reconstructed = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
            entry: &bound.entry,
            overrides: Some(&node.overrides()),
            node: identity.node.clone(),
            logical_session,
            checkout: persisted.checkout.clone(),
            provider_effect_key: authority.provider_effect_key.as_deref(),
        })
        .map_err(|error| BridgeError::ConfigInvalid {
            reason: format!("frozen provider attempt cannot be reconstructed: {error}"),
        })?;
        if reconstructed.selection != identity.selection {
            return Err(BridgeError::ConfigMismatch {
                field: "provider_selection",
            });
        }
        if reconstructed.frozen != *persisted {
            return Err(BridgeError::ConfigMismatch {
                field: "provider_effect",
            });
        }
        let candidate_ordinal = match logical_session {
            FrozenProviderLogicalSessionV1::Preflight { candidate_ordinal }
            | FrozenProviderLogicalSessionV1::Execute { candidate_ordinal } => candidate_ordinal,
        };
        let selected_model = identity
            .selection
            .candidates()
            .get(usize::from(candidate_ordinal))
            .cloned()
            .ok_or_else(|| BridgeError::ConfigInvalid {
                reason: "frozen provider candidate is outside the admitted selection".into(),
            })?;
        // R2f1b routing (slice 2b2, R-3). Selection is EXACT — `checkout_digest ==
        // checkout_fingerprint` — and `bind_custody_plan` re-verifies it, so a V3 attempt either
        // carries the one plan frozen for its own checkout or refuses. A V2 route (no contract)
        // takes neither branch and is byte-identical to before.
        let provider_effect = match &authority.r2f1b {
            None => reconstructed.bound,
            Some(r2f1b) => {
                let plan = bridge_core::execution_policy::select_custody_plan_v1(
                    &r2f1b.contract,
                    &persisted.checkout,
                )
                .map_err(|error| BridgeError::ConfigInvalid {
                    reason: format!("R2f1b custody plan cannot be selected: {error}"),
                })?;
                match plan {
                    None => reconstructed.bound,
                    Some(plan) => reconstructed
                        .bound
                        .bind_custody_plan(Arc::new(
                            bridge_core::execution_policy::BoundWorktreeCustodyV1 {
                                attempt: r2f1b.attempt.clone(),
                                origin_attempt_id: authority.run_spec.attempt_id.clone(),
                                node: identity.node.clone(),
                                plan: plan.clone(),
                            },
                        ))
                        .map_err(|error| BridgeError::ConfigInvalid {
                            reason: format!("R2f1b custody plan cannot be bound: {error}"),
                        })?,
                }
            }
        };
        Ok(FrozenBoundEntryUse {
            bound,
            provider_effect: Arc::new(provider_effect),
            config: EffectiveConfig {
                model: selected_model,
                effort: identity.selection.effective_effort,
                mode: identity.selection.effective_mode.clone(),
            },
        })
    }

    async fn resolve_frozen_entry(
        &self,
        frozen: FrozenBoundEntryUse,
        diagnostic: Arc<dyn DiagnosticObserver>,
    ) -> Result<FrozenAttemptUse, (BridgeError, FrozenBoundEntryUse)> {
        match self
            .registry
            .resolve_bound(&frozen.bound, &frozen.provider_effect, diagnostic)
            .await
        {
            Ok(backend) => Ok(FrozenAttemptUse { frozen, backend }),
            Err(error) => Err((error, frozen)),
        }
    }

    /// Compute the configured workload partition without resolving or spawning
    /// any agent backend.
    pub fn workload_fingerprint(&self, graph: &WorkflowGraph) -> (String, bool) {
        crate::graph::workload_fingerprint(graph, self.registry.as_ref())
    }

    fn preflight_candidates(entry: &AgentEntry) -> Vec<Option<String>> {
        std::iter::once(entry.model.clone())
            .chain(entry.fallback_models.iter().cloned().map(Some))
            .collect()
    }

    /// If a bound slot was retired by a same-generation retry invalidation (no `Registry::apply`
    /// reload occurred), adopt the fresh replacement slot for the exact same generation and entry.
    /// If a concurrent config reload bumped `registry_generation` or replaced `entry`, refuse to
    /// switch generations and keep `current` (Issue #212).
    fn rebind_same_generation(&self, current: &Arc<BoundEntryUseV1>) -> Arc<BoundEntryUseV1> {
        if !current.lease.is_retired() {
            return Arc::clone(current);
        }
        if let Some(fresh) = self.registry.bind_entry_use(&current.entry.id) {
            if fresh.registry_generation() == current.registry_generation()
                && Arc::ptr_eq(&fresh.entry, &current.entry)
            {
                return Arc::new(fresh);
            }
        }
        Arc::clone(current)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn ensure_agent_preflight(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        diagnostic_factory: &Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: &Option<PromptDispatchBarrier>,
        cancel: &CancellationToken,
        entry: Arc<AgentEntry>,
        cache: &PreflightCache,
        cleanup_tracker: &WorkflowCleanupTracker,
    ) -> Result<PreflightDecision, PreflightFailure> {
        self.ensure_agent_preflight_bound(
            wf_id,
            node,
            run_id,
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            cancel,
            entry,
            None,
            cache,
            cleanup_tracker,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_agent_preflight_bound(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        diagnostic_factory: &Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: &Option<PromptDispatchBarrier>,
        cancel: &CancellationToken,
        entry: Arc<AgentEntry>,
        bound: Option<Arc<BoundEntryUseV1>>,
        cache: &PreflightCache,
        cleanup_tracker: &WorkflowCleanupTracker,
    ) -> Result<PreflightDecision, PreflightFailure> {
        self.ensure_preflight(
            wf_id,
            node,
            run_id,
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            cancel,
            PreflightSource::Legacy {
                entry: Arc::new({
                    let mut entry = (*entry).clone();
                    let config = node.effective_config(&entry);
                    entry.model = config.model;
                    entry.effort = config.effort;
                    entry.mode = config.mode;
                    entry
                }),
                bound,
            },
            cache,
            cleanup_tracker,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_frozen_preflight(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        diagnostic_factory: &Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: &Option<PromptDispatchBarrier>,
        cancel: &CancellationToken,
        authority: &FrozenWorkflowAuthority,
        cache: &PreflightCache,
        cleanup_tracker: &WorkflowCleanupTracker,
    ) -> Result<PreflightDecision, PreflightFailure> {
        let identity = authority
            .node_identity(node)
            .map_err(|error| PreflightFailure::Hard {
                message: format!("frozen preflight identity mismatch: {error:?}"),
                failure_class: classify_failure(&error),
                retain_in_run_cache: false,
            })?;
        self.ensure_preflight(
            wf_id,
            node,
            run_id,
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            cancel,
            PreflightSource::Bound {
                authority,
                identity,
            },
            cache,
            cleanup_tracker,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_preflight(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        diagnostic_factory: &Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: &Option<PromptDispatchBarrier>,
        cancel: &CancellationToken,
        source: PreflightSource<'_>,
        cache: &PreflightCache,
        cleanup_tracker: &WorkflowCleanupTracker,
    ) -> Result<PreflightDecision, PreflightFailure> {
        if !source.preflight() {
            return Ok(PreflightDecision {
                selected_model: source.primary_model(),
                substituted_from: None,
                candidate_ordinal: 0,
            });
        }

        let cache_key = source.cache_key();
        let cell = {
            let mut cache = cache.lock().await;
            cache
                .entry(cache_key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                .clone()
        };

        // The cell single-flights concurrent first misses. Successful decisions
        // remain in the run cache. A failure is evicted only when it is both
        // pre-acceptance and proven clean; every unproven or accepted failure
        // remains cached so another node in this run cannot replay possibly
        // accepted work or reuse a session with protective cleanup debt.
        let result = cell
            .get_or_init(|| async {
                self.run_agent_preflight_uncached(
                    wf_id,
                    node,
                    run_id,
                    ctx,
                    diagnostic_factory,
                    prompt_dispatch,
                    cancel,
                    source.clone(),
                    cleanup_tracker,
                )
                .await
            })
            .await
            .clone();
        if result.is_err()
            && !result
                .as_ref()
                .is_err_and(PreflightFailure::retain_in_run_cache)
        {
            let mut cache = cache.lock().await;
            if cache
                .get(&cache_key)
                .is_some_and(|cached| Arc::ptr_eq(cached, &cell))
            {
                cache.remove(&cache_key);
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_agent_preflight_uncached(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        diagnostic_factory: &Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: &Option<PromptDispatchBarrier>,
        cancel: &CancellationToken,
        source: PreflightSource<'_>,
        cleanup_tracker: &WorkflowCleanupTracker,
    ) -> Result<PreflightDecision, PreflightFailure> {
        let candidates = source.candidates();
        let agent = source.agent().clone();
        let primary_model = source.primary_model();
        let mut attempts = Vec::new();
        let mut retain_exhausted_failure = false;
        let mut active_legacy_bound = match &source {
            PreflightSource::Legacy { bound, .. } => bound.clone(),
            PreflightSource::Bound { .. } => None,
        };
        for (idx, model) in candidates.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(PreflightFailure::Canceled);
            }
            let attempt_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);
            let diagnostic = diagnostic_factory.make(
                &node.id,
                PREFLIGHT_OBSERVER_ATTEMPT_BASE.saturating_add(attempt_no),
            );
            let started = std::time::Instant::now();
            let mut usage: Option<UsageSnapshot> = None;
            let mut reason: Option<String> = None;

            let session = match SessionId::parse(format!(
                "workflow-preflight-{wf_id}-{}-{}-{run_id}-{attempt_no}",
                agent.as_str(),
                node.id.as_str()
            )) {
                Ok(session) => session,
                Err(error) => {
                    return Err(PreflightFailure::Hard {
                        message: format!("preflight failed to build session id: {error:?}"),
                        failure_class: classify_failure(&error),
                        retain_in_run_cache: false,
                    });
                }
            };

            // Every fallible piece of turn metadata is constructed BEFORE the
            // first backend effect (the ordinary node path orders itself the
            // same way): a failure here has provably performed zero
            // configurations, so evicting it from the run cache is the
            // proven-clean case by construction.
            #[cfg(test)]
            if self
                .preflight_metadata_fault
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(PreflightFailure::Hard {
                    message: "injected preflight metadata fault".into(),
                    failure_class: FailureClass::Other,
                    retain_in_run_cache: false,
                });
            }
            let preflight_turn_id =
                bridge_core::attestation::generate_turn_id().map_err(|error| {
                    PreflightFailure::Hard {
                        message: format!(
                            "preflight failed to mint turn evidence correlation: {error:?}"
                        ),
                        failure_class: classify_failure(&error),
                        retain_in_run_cache: false,
                    }
                })?;
            let preflight_context =
                ContextId::parse(session.as_str().to_string()).map_err(|error| {
                    PreflightFailure::Hard {
                        message: format!("preflight failed to bind context: {error:?}"),
                        failure_class: classify_failure(&error),
                        retain_in_run_cache: false,
                    }
                })?;
            let preflight_op = OperationId::parse(format!(
                "workflow-preflight-{}-{attempt_no}",
                node.id.as_str()
            ))
            .map_err(|error| PreflightFailure::Hard {
                message: format!("preflight failed to bind operation: {error:?}"),
                failure_class: classify_failure(&error),
                retain_in_run_cache: false,
            })?;

            let config = match &source {
                PreflightSource::Legacy { entry, .. } => node.effective_config(entry),
                PreflightSource::Bound { identity, .. } => EffectiveConfig {
                    model: identity.selection.effective_model.clone(),
                    effort: identity.selection.effective_effort,
                    mode: identity.selection.effective_mode.clone(),
                },
            };
            let preflight_config = EffectiveConfig {
                model: model.clone(),
                ..config
            };
            enum PreflightPrepared {
                Legacy {
                    bound: Option<Arc<bridge_core::ports::BoundEntryUseV1>>,
                },
                Bound(FrozenBoundEntryUse),
            }
            let preflight_target = match &source {
                PreflightSource::Legacy { .. } => {
                    let bound = match &mut active_legacy_bound {
                        Some(bound) => {
                            *bound = self.rebind_same_generation(bound);
                            Some(Arc::clone(bound))
                        }
                        None if !self.registry.supports_admitted_resolution() => None,
                        None => None,
                    };
                    PreflightPrepared::Legacy { bound }
                }
                PreflightSource::Bound { authority, .. } => {
                    let frozen = (|| {
                        let candidate_ordinal =
                            u16::try_from(idx).map_err(|_| BridgeError::ConfigInvalid {
                                reason: "frozen preflight candidate ordinal overflow".into(),
                            })?;
                        self.bind_frozen_entry(
                            authority,
                            node,
                            FrozenProviderLogicalSessionV1::Preflight { candidate_ordinal },
                        )
                    })();
                    match frozen {
                        Ok(frozen) => PreflightPrepared::Bound(frozen),
                        Err(error) => {
                            let mut prepared = self
                                .prepare_accounting(node, "preflight", &preflight_config)
                                .await
                                .map_err(PreflightFailure::Accounting)?;
                            settle_accounting_preparation(&mut prepared, error.clone())
                                .await
                                .map_err(PreflightFailure::Accounting)?;
                            return Err(PreflightFailure::Hard {
                                message: format!(
                                    "frozen preflight binding refused before effects: {error:?}"
                                ),
                                failure_class: classify_failure(&error),
                                retain_in_run_cache: false,
                            });
                        }
                    }
                }
            };
            let (accounting_config, billing_snapshot) = match &preflight_target {
                PreflightPrepared::Legacy { bound: Some(bound) } => (
                    EffectiveConfig {
                        model: model.clone(),
                        ..node.effective_config(&bound.entry)
                    },
                    bound.billing_snapshot(),
                ),
                PreflightPrepared::Legacy { bound: None } => (preflight_config, None),
                PreflightPrepared::Bound(frozen) => {
                    (preflight_config, frozen.bound.billing_snapshot())
                }
            };
            let mut prepared = self
                .prepare_accounting_with_billing(
                    node,
                    "preflight",
                    &accounting_config,
                    billing_snapshot,
                )
                .await
                .map_err(PreflightFailure::Accounting)?;
            let acquired: Result<WorkflowAttemptUse, (BridgeError, RetryInvalidation)> =
                match preflight_target {
                    PreflightPrepared::Legacy { bound } => {
                        let resolved_result = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(PreflightFailure::Canceled),
                            result = async {
                                match &bound {
                                    Some(bound) => {
                                        self.registry
                                            .resolve_bound_entry(bound, diagnostic.clone())
                                            .await
                                    }
                                    None => {
                                        self.registry
                                            .resolve_observed(&agent, diagnostic.clone())
                                            .await
                                    }
                                }
                            } => result,
                        };
                        match resolved_result {
                            Ok(resolved) => {
                                let mut config = node.effective_config(&resolved.entry);
                                config.model = model.clone();
                                Ok(WorkflowAttemptUse::Legacy {
                                    resolved,
                                    config,
                                    bound,
                                })
                            }
                            Err(error) => {
                                let invalidation = match bound {
                                    Some(bound) => RetryInvalidation::LegacyBound(bound),
                                    None => RetryInvalidation::Legacy(agent.clone()),
                                };
                                Err((error, invalidation))
                            }
                        }
                    }
                    PreflightPrepared::Bound(frozen) => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(PreflightFailure::Canceled),
                            result = self.resolve_frozen_entry(frozen, diagnostic.clone()) => {
                                result
                                    .map(WorkflowAttemptUse::Bound)
                                    .map_err(|(error, frozen)| {
                                        (error, frozen.into_retry_invalidation())
                                    })
                            }
                        }
                    }
                };
            let attempt_use = match acquired {
                Ok(attempt_use) => attempt_use,
                Err((error, invalidation)) => {
                    settle_accounting_preparation(&mut prepared, error.clone())
                        .await
                        .map_err(PreflightFailure::Accounting)?;
                    attempts.push(AttemptSummary {
                        attempt: attempt_no,
                        model: model.clone(),
                        duration: started.elapsed(),
                        usage: None,
                        reason: format!("resolve error: {error:?}"),
                    });
                    if idx + 1 < candidates.len() {
                        invalidation.apply(self.registry.as_ref()).await;
                        if let Some(bound) = &mut active_legacy_bound {
                            *bound = self.rebind_same_generation(bound);
                        }
                        tracing::warn!(
                            agent = agent.as_str(),
                            model = %model_label(model.as_deref()),
                            error = ?error,
                            "workflow preflight fallback after resolve error"
                        );
                        continue;
                    }
                    break;
                }
            };
            if cancel.is_cancelled() {
                return Err(PreflightFailure::Canceled);
            }

            if !accounting_selection_matches(&prepared, Some(attempt_use.selection())) {
                let error = BridgeError::ConfigMismatch {
                    field: "accounting_selection",
                };
                return Err(PreflightFailure::Accounting(
                    AccountingFailureV1::from(error)
                        .settle(prepared.take())
                        .await,
                ));
            }
            let configure_result = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = preserve_then_cleanup_cold_session(
                        &node.id,
                        attempt_use.backend(),
                        &session,
                        &diagnostic,
                        ColdCleanupAction::Forget,
                        cleanup_tracker,
                        // R2f1b non-success cold exit (repair RC): preflight cancelled while its configure was in flight.
                        ColdExitV1::Cancellation,
                    ).await;
                    return Err(PreflightFailure::Canceled);
                }
                result = attempt_use.configure_session(&session, ctx.session_cwd.clone()) => result,
            };
            if let Err(error) = configure_result {
                let cleanup_result = preserve_then_cleanup_cold_session(
                    &node.id,
                    attempt_use.backend(),
                    &session,
                    &diagnostic,
                    ColdCleanupAction::Forget,
                    cleanup_tracker,
                    // R2f1b non-success cold exit (repair RC): preflight configure failed.
                    ColdExitV1::Failure,
                )
                .await;
                settle_accounting_preparation(&mut prepared, error.clone())
                    .await
                    .map_err(PreflightFailure::Accounting)?;
                attempts.push(AttemptSummary {
                    attempt: attempt_no,
                    model: model.clone(),
                    duration: started.elapsed(),
                    usage: None,
                    reason: match &cleanup_result {
                        Ok(BackendCleanupDispositionV1::Complete) => {
                            format!("configure error: {error:?}")
                        }
                        Ok(disposition) => format!(
                            "configure error: {error:?}; cleanup incomplete: {disposition:?}"
                        ),
                        Err(cleanup_error) => {
                            format!("configure error: {error:?}; cleanup error: {cleanup_error:?}")
                        }
                    },
                });
                let cleanup_proven_complete =
                    matches!(cleanup_result, Ok(BackendCleanupDispositionV1::Complete));
                if idx + 1 < candidates.len() && cleanup_proven_complete {
                    attempt_use
                        .into_retry_invalidation(&agent)
                        .apply(self.registry.as_ref())
                        .await;
                    if let Some(bound) = &mut active_legacy_bound {
                        *bound = self.rebind_same_generation(bound);
                    }
                    tracing::warn!(
                        agent = agent.as_str(),
                        model = %model_label(model.as_deref()),
                        error = ?error,
                        "workflow preflight fallback after configure error"
                    );
                    continue;
                }
                retain_exhausted_failure = !cleanup_proven_complete;
                break;
            }
            // ENUMERATED CHECKOUT SITE (preflight). A preflight session configures through the
            // same bound spec as the node's own attempt, so under V3 it materializes a checkout
            // too, and §5.1's "every materialized checkout" admits no exception for it.
            cleanup_tracker.record_checkout(&node.id, &session, attempt_use.backend());
            if cancel.is_cancelled() {
                let _ = preserve_then_cleanup_cold_session(
                    &node.id,
                    attempt_use.backend(),
                    &session,
                    &diagnostic,
                    ColdCleanupAction::Forget,
                    cleanup_tracker,
                    // R2f1b non-success cold exit (repair RC): preflight cancelled after configure.
                    ColdExitV1::Cancellation,
                )
                .await;
                return Err(PreflightFailure::Canceled);
            }

            attempt_use
                .backend()
                .configure_turn(
                    &session,
                    TurnMeta {
                        context_id: preflight_context,
                        generation: u64::from(attempt_no),
                        op: preflight_op,
                        turn_id: preflight_turn_id.clone(),
                        requested_mode: HarvestSanitizationMode::Off,
                        prefix_attestation_request:
                            bridge_core::attestation::PrefixAttestationRequest::Disabled,
                        liveness: observed_workflow_turn_liveness_v1(source.frozen_controls(), ctx),
                    },
                )
                .await;
            let rich_sink = ctx
                .make_rich_sink
                .as_ref()
                .map(|factory| factory.make(&node.id));
            let activity = rich_sink
                .as_ref()
                .and_then(|sink| sink.attempt_recorder())
                .unwrap_or_else(|| Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder));
            let stream = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancel_and_forget_preflight_session(
                        &node.id,
                        attempt_use.backend(),
                        &session,
                        &diagnostic,
                        cleanup_tracker,
                    ).await;
                    return Err(PreflightFailure::Canceled);
                }
                result = async {
                    if let Some(barrier) = prompt_dispatch {
                        barrier().await;
                    }
                    // Registration happens only after the durable prompt
                    // barrier is polled. Preflight is a genuine provider turn,
                    // so accepted or indeterminate work must participate in
                    // the same bounded attempt evidence population as nodes.
                    let terminal_evidence = match rich_sink.as_ref() {
                        Some(sink) => sink
                            .terminal_evidence_for_turn(
                                attempt_use.backend().terminal_evidence_capability(),
                                u64::from(attempt_no),
                                session.as_str(),
                                preflight_turn_id.as_str(),
                            )?
                            .unwrap_or_else(|| {
                                Arc::new(
                                    bridge_core::terminal_evidence::SharedTurnEvidence::unsupported(),
                                )
                            }),
                        None => Arc::new(
                            bridge_core::terminal_evidence::SharedTurnEvidence::unsupported(),
                        ),
                    };
                    prompt_accounted_turn(attempt_use.backend(), &mut prepared,
                        Some(attempt_use.selection()),
                        &session,
                        vec![Part {
                            text: WORKFLOW_PREFLIGHT_PROMPT.to_string(),
                        }],
                        BackendObservers::new(diagnostic.clone(), rich_sink.clone())
                            .with_attempt_telemetry(activity.clone(), terminal_evidence),
                    ).await
                } => result,
            };
            if cancel.is_cancelled() {
                cancel_and_forget_preflight_session(
                    &node.id,
                    attempt_use.backend(),
                    &session,
                    &diagnostic,
                    cleanup_tracker,
                )
                .await;
                return Err(PreflightFailure::Canceled);
            }
            let mut stream = match stream {
                Ok(stream) => stream,
                Err(error) => {
                    let settlement =
                        settle_accounting_preparation(&mut prepared, error.clone()).await;
                    let may_have_been_accepted = match &error {
                        BridgeError::AgentFailure { diagnostic } => {
                            diagnostic.prompt_may_have_been_accepted()
                        }
                        _ => true,
                    };
                    let cleanup_result = if may_have_been_accepted {
                        cancel_and_forget_preflight_session(
                            &node.id,
                            attempt_use.backend(),
                            &session,
                            &diagnostic,
                            cleanup_tracker,
                        )
                        .await;
                        None
                    } else {
                        Some(
                            preserve_then_cleanup_cold_session(
                                &node.id,
                                attempt_use.backend(),
                                &session,
                                &diagnostic,
                                ColdCleanupAction::Forget,
                                cleanup_tracker,
                                // R2f1b non-success cold exit (repair RC): preflight prompt-open failed and the prompt was provably not accepted.
                                ColdExitV1::Failure,
                            )
                            .await,
                        )
                    };
                    settlement.map_err(PreflightFailure::Accounting)?;
                    attempts.push(AttemptSummary {
                        attempt: attempt_no,
                        model: model.clone(),
                        duration: started.elapsed(),
                        usage: None,
                        reason: match cleanup_result.as_ref() {
                            _ if matches!(error, BridgeError::BudgetRefused { .. }) => {
                                format!("prompt error: {}", error.client_message())
                            }
                            Some(Ok(BackendCleanupDispositionV1::Complete)) | None => {
                                format!("prompt error: {error:?}")
                            }
                            Some(Ok(disposition)) => format!(
                                "prompt error: {error:?}; cleanup incomplete: {disposition:?}"
                            ),
                            Some(Err(cleanup_error)) => {
                                format!("prompt error: {error:?}; cleanup error: {cleanup_error:?}")
                            }
                        },
                    });
                    if may_have_been_accepted {
                        return Err(PreflightFailure::Hard {
                            message: format!(
                                "preflight stopped for agent {} because prompt acceptance could not be excluded: {}",
                                agent.as_str(),
                                format_attempt_summaries(&attempts)
                            ),
                            failure_class: classify_failure(&error),
                            retain_in_run_cache: true,
                        });
                    }
                    let cleanup_proven_complete = matches!(
                        cleanup_result,
                        Some(Ok(BackendCleanupDispositionV1::Complete))
                    );
                    if idx + 1 < candidates.len() && cleanup_proven_complete {
                        attempt_use
                            .into_retry_invalidation(&agent)
                            .apply(self.registry.as_ref())
                            .await;
                        if let Some(bound) = &mut active_legacy_bound {
                            *bound = self.rebind_same_generation(bound);
                        }
                        tracing::warn!(
                            agent = agent.as_str(),
                            model = %model_label(model.as_deref()),
                            error = ?error,
                            "workflow preflight fallback after prompt error"
                        );
                        continue;
                    }
                    retain_exhausted_failure = !cleanup_proven_complete;
                    break;
                }
            };

            let mut text = String::new();
            let mut saw_done = false;
            let mut replay_barrier = false;
            loop {
                tokio::select! {
                    biased;
                    item = stream.next() => match item {
                        Some(Ok(Update::Text(chunk) | Update::FinalAnswer(chunk))) =>
                            text.push_str(&chunk),
                        Some(Ok(Update::Usage(mut next_usage))) => {
                            if let Some(previous) = &usage {
                                next_usage.merge_missing_from(previous);
                            }
                            usage = Some(next_usage);
                        }
                        Some(Ok(Update::Permission(_))) => {}
                        Some(Ok(Update::Done { stop_reason, .. })) => {
                            saw_done = true;
                            if stop_reason != STOP_REASON_CANCELLED {
                                break;
                            }
                            reason = Some("preflight canceled by agent".to_string());
                            break;
                        }
                        Some(Err(error)) => {
                            reason = Some(format!("stream error: {error:?}"));
                            replay_barrier = true;
                            break;
                        }
                        None => {
                            reason = Some("stream ended before terminal Done".to_string());
                            replay_barrier = true;
                            break;
                        }
                    },
                    _ = cancel.cancelled() => {
                        cancel_and_forget_preflight_session(
                            &node.id,
                            attempt_use.backend(),
                            &session,
                            &diagnostic,
                            cleanup_tracker,
                        ).await;
                        return Err(PreflightFailure::Canceled);
                    }
                }
            }

            // The preflight verdict, computed BEFORE the teardown so the exit can be named
            // (repair RC). Its fourth conjunct below requires exact Complete cleanup; a preflight
            // that answered PONG and then failed or protectively retained its cleanup is a cleanup
            // failure, not a checkout to preserve.
            let preflight_ok = saw_done && reason.is_none() && is_exact_preflight_pong(&text);
            let cleanup_result = if replay_barrier {
                cancel_and_forget_preflight_session(
                    &node.id,
                    attempt_use.backend(),
                    &session,
                    &diagnostic,
                    cleanup_tracker,
                )
                .await;
                None
            } else {
                Some(
                    preserve_then_cleanup_cold_session(
                        &node.id,
                        attempt_use.backend(),
                        &session,
                        &diagnostic,
                        ColdCleanupAction::Forget,
                        cleanup_tracker,
                        if preflight_ok {
                            ColdExitV1::Success
                        } else {
                            ColdExitV1::Failure
                        },
                    )
                    .await,
                )
            };

            if saw_done
                && reason.is_none()
                && is_exact_preflight_pong(&text)
                && matches!(
                    cleanup_result,
                    Some(Ok(BackendCleanupDispositionV1::Complete))
                )
            {
                let substituted_from = if model != &primary_model {
                    Some(model_label(primary_model.as_deref()))
                } else {
                    None
                };
                if let Some(from) = &substituted_from {
                    let to = model_label(model.as_deref());
                    tracing::warn!(
                        agent = agent.as_str(),
                        from = %from,
                        to = %to,
                        "workflow preflight selected fallback model"
                    );
                    if let Some(factory) = &ctx.make_rich_sink {
                        let sink = factory.make(&node.id);
                        sink.record(bridge_core::orch::OrchEventKind::Progress {
                            progress: bridge_core::orch::ProgressPayload::legacy(format!(
                                "workflow preflight selected fallback model for agent {}: {from} -> {to}",
                                agent.as_str()
                            )),
                        });
                        let _ = sink.flush().await;
                    }
                }
                let decision = PreflightDecision {
                    selected_model: model.clone(),
                    substituted_from,
                    candidate_ordinal: u16::try_from(idx).map_err(|_| PreflightFailure::Hard {
                        message: "preflight candidate ordinal overflow".into(),
                        failure_class: FailureClass::Other,
                        retain_in_run_cache: false,
                    })?,
                };
                return Ok(decision);
            }

            let reason = match cleanup_result {
                Some(Err(error)) => format!("cleanup error: {error:?}"),
                Some(Ok(BackendCleanupDispositionV1::Complete)) | None => {
                    reason.unwrap_or_else(|| {
                        if !saw_done {
                            "stream ended before terminal Done".to_string()
                        } else if text.trim().is_empty() {
                            "empty final".to_string()
                        } else {
                            format!("unexpected smoke response: {text:?}")
                        }
                    })
                }
                Some(Ok(disposition)) => format!("cleanup incomplete: {disposition:?}"),
            };
            attempts.push(AttemptSummary {
                attempt: attempt_no,
                model: model.clone(),
                duration: started.elapsed(),
                usage: usage.clone(),
                reason: reason.clone(),
            });
            return Err(PreflightFailure::Hard {
                message: format!(
                    "preflight stopped for agent {} because the prompt was accepted and must not be replayed: {}",
                    agent.as_str(),
                    format_attempt_summaries(&attempts)
                ),
                failure_class: FailureClass::Other,
                retain_in_run_cache: true,
            });
        }

        Err(PreflightFailure::Hard {
            message: format!(
                "preflight exhausted for agent {} after {} model(s): {}",
                agent.as_str(),
                attempts.len(),
                format_attempt_summaries(&attempts)
            ),
            failure_class: FailureClass::Other,
            retain_in_run_cache: retain_exhausted_failure,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_local_chain(
        &self,
        _cold: ColdOwnershipV1,
        local: &LocalWorkflowFallbackV1,
        run: &mut WorkflowCandidateRunV1,
        rendered: &str,
        cancel: &CancellationToken,
        cleanup_tracker: &WorkflowCleanupTracker,
        wf_id: &str,
        run_id: &str,
        ctx: &WorkflowRunContext,
        diagnostic_factory: &Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: &Option<PromptDispatchBarrier>,
        preflight_cache: &PreflightCache,
        initial_preflight: Option<Result<PreflightDecision, PreflightFailure>>,
    ) -> Result<NodeRunOutput, AccountingFailureV1> {
        let mut admitted = local.admitted.clone();
        let mut initial_preflight = initial_preflight;
        if run.restored {
            let selected = run
                .routing
                .as_ref()
                .ok_or(BridgeError::InvalidStateTransition)?
                .progress();
            let candidate = &selected.chains[selected
                .selected_chain
                .ok_or(BridgeError::InvalidStateTransition)?]
            .steps[run.position - 1];
            admitted = local
                .admission
                .freeze_successor(&local.admitted.run_spec, &run.node, candidate)
                .await
                .map_err(|error| run.stop_with_failure(error.into()))?;
        }
        let mut preceding_output: Option<NodeRunOutput> = None;
        loop {
            let node = admitted
                .run_spec
                .graph
                .nodes
                .iter()
                .find(|node| node.id == run.node)
                .ok_or(BridgeError::InvalidStateTransition)?;
            let authority = FrozenWorkflowAuthority {
                run_spec: admitted.run_spec.clone(),
                provider_effect_key: admitted.provider_effect_key.clone(),
                r2f1b: admitted.r2f1b.clone(),
            };
            let first_visit = run.progress.visits.len();
            let mut output = self
                .run_cold_node(
                    wf_id,
                    node,
                    rendered.into(),
                    run_id,
                    cancel,
                    ctx,
                    diagnostic_factory,
                    prompt_dispatch,
                    cleanup_tracker,
                    preflight_cache,
                    Some(&authority),
                    initial_preflight.take(),
                    None,
                    Some(run),
                )
                .await
                .map_err(|failure| run.stop_with_failure(failure))?;
            if output.ok {
                return Ok(output);
            }
            let mut failure = run.failure.take().unwrap_or_else(|| {
                output
                    .primary_error
                    .clone()
                    .unwrap_or(BridgeError::InvalidStateTransition)
                    .into()
            });
            if failure.persistence.is_some() || run.restored_accounting_failure(&failure) {
                return Err(run.stop_with_failure(failure));
            }
            let dispatched = run.observed.load(std::sync::atomic::Ordering::Acquire)
                || run.progress.visits[first_visit..]
                    .iter()
                    .any(|visit| visit.phase.dispatched());
            if !dispatched && (!run.restored || run.preparation_substituted) {
                if let Some(preceding) = preceding_output.take() {
                    if cancel.is_cancelled() {
                        let origin = output.harvest.origin;
                        output.harvest = preceding.harvest;
                        output.harvest.origin = origin;
                    } else {
                        output = preceding;
                    }
                }
            }
            // Cancellation settlement (including cancel/cleanup errors) belongs to the
            // ordinary attempt. It never authorizes a routing transition.
            if cancel.is_cancelled() {
                return Ok(output);
            }
            let guard = run.authority_guard.clone();
            let next = run.transition(failure.clone(), cancel, |c| {
                if guard.as_ref().is_none_or(|guard| guard()) {
                    Ok(c.clone())
                } else {
                    Err(BridgeError::ConfigMismatch {
                        field: "fallback_authority",
                    })
                }
            });
            let selected = match next {
                Ok(selected) => selected,
                Err(final_failure) => {
                    failure = final_failure;
                    if failure.persistence.is_some() || run.restored_accounting_failure(&failure) {
                        return Err(run.stop_with_failure(failure));
                    }
                    return Ok(output);
                }
            };
            preceding_output = Some(output);
            admitted = match local
                .admission
                .freeze_successor(&local.admitted.run_spec, &node.id, &selected)
                .await
            {
                Ok(admitted) => admitted,
                Err(error) if run.restored => {
                    return Err(run.stop_with_failure(error.into()));
                }
                Err(_) => return Ok(preceding_output.take().unwrap()),
            };
        }
    }

    async fn prepare_candidate_visit(
        &self,
        run: &mut WorkflowCandidateRunV1,
        node: &WorkflowNode,
        authority: &FrozenWorkflowAuthority,
        existing_frozen: Option<&FrozenBoundEntryUse>,
    ) -> Result<(PreparedAccountingTurnV1, Option<FrozenBoundEntryUse>), AccountingFailureV1> {
        if !run
            .routing
            .as_ref()
            .ok_or(BridgeError::InvalidStateTransition)?
            .scope_guard()()
        {
            return Err(BridgeError::InvalidStateTransition.into());
        }
        let owned_frozen = match existing_frozen {
            Some(_) => None,
            None => Some(self.bind_frozen_entry(
                authority,
                node,
                FrozenProviderLogicalSessionV1::Execute {
                    candidate_ordinal: 0,
                },
            )?),
        };
        let frozen = existing_frozen
            .or(owned_frozen.as_ref())
            .expect("frozen bound entry present");
        let expected = if run.position == 0 {
            &run.progress.source
        } else {
            &run.progress.chains[run
                .routing
                .as_ref()
                .ok_or(BridgeError::InvalidStateTransition)?
                .progress()
                .selected_chain
                .ok_or(BridgeError::InvalidStateTransition)?]
            .steps[run.position - 1]
        };
        if !candidate_matches_admission(expected, frozen) {
            return Err(BridgeError::ConfigMismatch {
                field: "fallback_candidate",
            }
            .into());
        }
        let registry = self.registry.clone();
        let poll_authority = authority.clone();
        let bound_node = node.clone();
        let expected = expected.clone();
        run.poll_guard = Some(Arc::new(move || {
            WorkflowExecutor::new(registry.clone())
                .bind_frozen_entry(
                    &poll_authority,
                    &bound_node,
                    FrozenProviderLogicalSessionV1::Execute {
                        candidate_ordinal: 0,
                    },
                )
                .is_ok_and(|frozen| candidate_matches_admission(&expected, &frozen))
        }));
        let context = ContextId::parse(bridge_core::ids::AttemptId::mint()?.as_str())?;
        let accounting = self
            .accounting
            .as_ref()
            .ok_or(BridgeError::InvalidStateTransition)?;
        let selected_chain = run
            .routing
            .as_ref()
            .ok_or(BridgeError::InvalidStateTransition)?
            .progress()
            .selected_chain;
        let selection = accounting.select_with_billing(
            &node.id,
            &node.agent,
            "node",
            &frozen.config,
            frozen.bound.billing_snapshot().cloned(),
        )?;
        if selection.selection().owner.attempt_id != authority.run_spec.attempt_id {
            return Err(BridgeError::InvalidStateTransition.into());
        }
        let prepared = selection
            .prepare_candidate(
                &*run.store,
                &run.task,
                &run.node,
                &mut run.progress,
                selected_chain,
                run.position,
                context,
            )
            .await?;
        Ok((prepared, owned_frozen))
    }

    /// Run one node through cold execution or its admitted dispatcher.
    #[allow(clippy::too_many_arguments)]
    async fn run_node(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        vars: &HashMap<&str, &str>,
        run_id: &str,
        cancel: &CancellationToken,
        ctx: &WorkflowRunContext,
        diagnostic_factory: &Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: &Option<PromptDispatchBarrier>,
        cleanup_tracker: &WorkflowCleanupTracker,
        dispatcher: Option<&Arc<dyn WorkflowNodeDispatcher>>,
        preflight_cache: &PreflightCache,
        frozen_authority: Option<&FrozenWorkflowAuthority>,
    ) -> Result<NodeRunOutput, AccountingFailureV1> {
        if cancel.is_cancelled() {
            return Ok(node_run_output(
                wf_id,
                node,
                run_id,
                ctx,
                format!("[node {} canceled]", node.id.as_str()),
                false,
                None,
                NodeDisposition::Canceled,
                CompletionBodyOrigin::BridgeSyntheticCancellation,
            )?);
        }
        if let Some(d) = dispatcher {
            if frozen_authority.is_some() {
                return Err(BridgeError::BindUnsupported.into());
            }
            let rendered = render(&node.prompt_template, vars);
            let node_obs_ctx = node_turn_context(wf_id, node, run_id, ctx, None, None, None, 0)?;
            ctx.observer
                .record(&ObsEvent::NodeStarted { ctx: &node_obs_ctx });
            let mut warm_bound = self.registry.bind_entry_use(&node.agent).map(Arc::new);
            let entry_snapshot = warm_bound
                .as_ref()
                .map(|b| Arc::clone(&b.entry))
                .or_else(|| {
                    (!self.registry.supports_admitted_resolution())
                        .then(|| self.registry.entry_snapshot(&node.agent))
                        .flatten()
                });
            let (checkout_overrides, obs_model, obs_effort, obs_mode) =
                if let Some(entry) = entry_snapshot.as_ref().filter(|entry| entry.preflight) {
                    let preflight_decision = match self
                        .ensure_agent_preflight_bound(
                            wf_id,
                            node,
                            run_id,
                            ctx,
                            diagnostic_factory,
                            prompt_dispatch,
                            cancel,
                            entry.clone(),
                            warm_bound.clone(),
                            preflight_cache,
                            cleanup_tracker,
                        )
                        .await
                    {
                        Ok(decision) => {
                            if let Some(bound) = &mut warm_bound {
                                *bound = self.rebind_same_generation(bound);
                            }
                            decision
                        }
                        Err(PreflightFailure::Accounting(failure)) => return Err(failure),
                        Err(PreflightFailure::Canceled) => {
                            let outcome = TurnOutcome::Canceled;
                            ctx.observer.record(&ObsEvent::NodeFinished {
                                ctx: &node_obs_ctx,
                                outcome: &outcome,
                            });
                            return Ok(node_run_output(
                                wf_id,
                                node,
                                run_id,
                                ctx,
                                format!("[node {} canceled]", node.id.as_str()),
                                false,
                                None,
                                NodeDisposition::Canceled,
                                CompletionBodyOrigin::BridgeSyntheticCancellation,
                            )?);
                        }
                        Err(PreflightFailure::Hard {
                            message,
                            failure_class,
                            ..
                        }) => {
                            let outcome = TurnOutcome::Failed(failure_class);
                            ctx.observer.record(&ObsEvent::NodeFinished {
                                ctx: &node_obs_ctx,
                                outcome: &outcome,
                            });
                            return Ok(node_run_output(
                                wf_id,
                                node,
                                run_id,
                                ctx,
                                format!("[node {} failed: {message}]", node.id.as_str()),
                                false,
                                None,
                                NodeDisposition::Failed,
                                CompletionBodyOrigin::BridgeSyntheticStreamError,
                            )?);
                        }
                    };
                    let mut eff = node.effective_config(entry);
                    eff.model = preflight_decision.selected_model.clone();
                    let checkout_overrides = (preflight_decision.substituted_from.is_some()
                        || node.model.is_some()
                        || node.effort.is_some()
                        || node.mode.is_some())
                    .then(|| AgentOverride {
                        model: preflight_decision.selected_model.clone(),
                        ..node.overrides()
                    });
                    (
                        checkout_overrides,
                        eff.model.clone(),
                        eff.effort
                            .as_ref()
                            .map(|e| format!("{e:?}").to_ascii_lowercase()),
                        eff.mode.clone(),
                    )
                } else {
                    let eff = entry_snapshot
                        .as_ref()
                        .map(|entry| node.effective_config(entry));
                    (
                        Some(node.overrides()),
                        eff.as_ref().and_then(|e| e.model.clone()),
                        eff.as_ref()
                            .and_then(|e| e.effort)
                            .map(|e| format!("{e:?}").to_ascii_lowercase()),
                        eff.and_then(|e| e.mode),
                    )
                };
            let attempt = 1_u32;
            // A successful prompt-open makes this path deliberately single-attempt:
            // terminal failures must leave the accepted prompt unreplayed.
            {
                let diagnostic = diagnostic_factory.make(&node.id, attempt);
                let obs_ctx = node_turn_context(
                    wf_id,
                    node,
                    run_id,
                    ctx,
                    obs_model.clone(),
                    obs_effort.clone(),
                    obs_mode.clone(),
                    attempt,
                )?;
                let mut config = entry_snapshot
                    .as_ref()
                    .map(|entry| node.effective_config(entry))
                    .unwrap_or_default();
                config.model = obs_model.clone();
                let mut prepared = self
                    .prepare_accounting_with_billing(
                        node,
                        "node",
                        &config,
                        warm_bound.as_ref().and_then(|b| b.billing_snapshot()),
                    )
                    .await?;
                let mut turn =
                    match if warm_bound.is_none() && self.registry.supports_admitted_resolution() {
                        Err(BridgeError::UnknownAgent {
                            id: node.agent.as_str().into(),
                        })
                    } else {
                        d.checkout_observed_with_overrides_bound(
                            wf_id,
                            node,
                            run_id,
                            ctx,
                            checkout_overrides.clone(),
                            warm_bound.as_deref(),
                            diagnostic.clone(),
                        )
                        .await
                    } {
                        Ok(t) => t,
                        Err(e) => {
                            settle_accounting_preparation(&mut prepared, e.clone()).await?;
                            let fail_out = TurnOutcome::Failed(classify_failure(&e));
                            ctx.observer.record(&ObsEvent::NodeFinished {
                                ctx: &node_obs_ctx,
                                outcome: &fail_out,
                            });
                            return Ok(node_run_output(
                                wf_id,
                                node,
                                run_id,
                                ctx,
                                format!("[node {} failed: {:?}]", node.id.as_str(), e),
                                false,
                                None,
                                NodeDisposition::Failed,
                                CompletionBodyOrigin::BridgeSyntheticStreamError,
                            )?);
                        }
                    };
                if cancel.is_cancelled() {
                    let cleanup = cleanup_warm_turn(
                        &node.id,
                        turn.cleanup,
                        NodeTurnExit::Normal,
                        diagnostic.clone(),
                        cleanup_tracker,
                    )
                    .await;
                    let (text, outcome) = match cleanup {
                        Ok(()) => (
                            format!("[node {} canceled]", node.id.as_str()),
                            TurnOutcome::Canceled,
                        ),
                        Err(error) => (
                            format!("[node {} cleanup failed: {:?}]", node.id.as_str(), error),
                            TurnOutcome::Failed(classify_failure(&error)),
                        ),
                    };
                    ctx.observer.record(&ObsEvent::NodeFinished {
                        ctx: &node_obs_ctx,
                        outcome: &outcome,
                    });
                    let disposition = NodeDisposition::from_turn(&outcome);
                    let origin = if matches!(disposition, NodeDisposition::Canceled) {
                        CompletionBodyOrigin::BridgeSyntheticCancellation
                    } else {
                        CompletionBodyOrigin::BridgeSyntheticStreamError
                    };
                    return Ok(node_run_output(
                        wf_id,
                        node,
                        run_id,
                        ctx,
                        text,
                        false,
                        None,
                        disposition,
                        origin,
                    )?);
                }

                let prefix_capability = turn.backend.prefix_attestation_capability();
                let node_harvest_mode = node.harvest_sanitization.unwrap_or_default();
                let prefix_attestation_request = match prefix_attestation_request_for_capability(
                    node_harvest_mode,
                    &prefix_capability,
                ) {
                    Ok(request) => request,
                    Err(error) => {
                        let cleanup = cleanup_warm_turn(
                            &node.id,
                            turn.cleanup,
                            NodeTurnExit::Normal,
                            diagnostic.clone(),
                            cleanup_tracker,
                        )
                        .await;
                        settle_accounting_preparation(&mut prepared, error.clone()).await?;
                        let text = match cleanup {
                            Ok(()) => {
                                format!("[node {} failed: {:?}]", node.id.as_str(), error)
                            }
                            Err(cleanup_error) => format!(
                                "[node {} cleanup failed after prefix setup error: {:?}]",
                                node.id.as_str(),
                                cleanup_error
                            ),
                        };
                        let outcome = TurnOutcome::Failed(classify_failure(&error));
                        ctx.observer.record(&ObsEvent::NodeFinished {
                            ctx: &node_obs_ctx,
                            outcome: &outcome,
                        });
                        return Ok(node_run_output(
                            wf_id,
                            node,
                            run_id,
                            ctx,
                            text,
                            false,
                            None,
                            NodeDisposition::Failed,
                            CompletionBodyOrigin::BridgeSyntheticStreamError,
                        )?);
                    }
                };
                turn.backend
                    .configure_turn(
                        &turn.session,
                        TurnMeta {
                            context_id: obs_ctx.session_id.clone(),
                            // NodeTurn carries no session-manager generation/op;
                            // mirror the cold-path convention: attempt-scoped
                            // generation and a synthesized workflow operation id.
                            generation: u64::from(attempt),
                            op: OperationId::parse(format!(
                                "workflow-{}-{attempt}",
                                node.id.as_str()
                            ))
                            .expect("workflow operation id is nonempty"),
                            turn_id: obs_ctx.turn_id.clone(),
                            requested_mode: node_harvest_mode,
                            prefix_attestation_request: prefix_attestation_request.clone(),
                            liveness: observed_workflow_turn_liveness_v1(
                                frozen_authority.map(|authority| &authority.run_spec.controls),
                                ctx,
                            ),
                        },
                    )
                    .await;
                let rendered_with_contract = append_prompt_contract(
                    rendered.clone(),
                    &prefix_capability,
                    &prefix_attestation_request,
                );
                let mut parts = vec![Part {
                    text: rendered_with_contract,
                }];
                if let Some(seed) = turn.seed {
                    parts.insert(
                        0,
                        Part {
                            text: format!("[Summary of earlier context in this session]\n{seed}"),
                        },
                    );
                }

                ctx.observer
                    .record(&ObsEvent::TurnStarted { ctx: &obs_ctx });
                let turn_start = std::time::Instant::now();
                let mut ttft_val: Option<std::time::Duration> = None;
                let rich_sink = ctx
                    .make_rich_sink
                    .as_ref()
                    .map(|factory| factory.make(&node.id));
                let activity = rich_sink
                    .as_ref()
                    .and_then(|sink| sink.attempt_recorder())
                    .unwrap_or_else(|| {
                        Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder)
                    });
                let (mut stream, terminal_evidence) = tokio::select! {
                    biased;
                    // Prompt-open is the ownership boundary. If the backend result
                    // and workflow cancellation are simultaneously ready, observe
                    // the concrete backend result first so a structured failure
                    // can arm warm-session expiry. A pending prompt still yields
                    // immediately to cancellation.
                    s = async {
                        if let Some(barrier) = prompt_dispatch {
                            barrier().await;
                        }
                        let terminal_evidence = match rich_sink.as_ref() {
                            Some(sink) => sink
                                .terminal_evidence_for_turn(
                                    turn.backend.terminal_evidence_capability(),
                                    u64::from(attempt),
                                    turn.session.as_str(),
                                    obs_ctx.turn_id.as_str(),
                                )?
                                .unwrap_or_else(|| {
                                    Arc::new(
                                        bridge_core::terminal_evidence::SharedTurnEvidence::unsupported(),
                                    )
                                }),
                            None => Arc::new(
                                bridge_core::terminal_evidence::SharedTurnEvidence::unsupported(),
                            ),
                        };
                        let stream = prompt_accounted_turn(&turn.backend, &mut prepared,
                            turn.selection.as_ref().map(|(agent, config)| (agent, config)),
                            &turn.session,
                            parts,
                            BackendObservers::new(diagnostic.clone(), rich_sink.clone())
                                .with_attempt_telemetry(activity.clone(), terminal_evidence.clone()),
                        ).await?;
                        Ok::<_, BridgeError>((stream, terminal_evidence))
                    } => match s {
                        Ok(s) => s,
                        Err(e) => {
                            let settlement = settle_accounting_preparation(&mut prepared, e.clone()).await;
                            turn
                                .cleanup
                                .arm_exit(&NodeTurnExit::Error(e.clone()));
                            if let Some(sink) = &rich_sink {
                                if let Err(flush_error) = sink.flush().await {
                                    eprintln!(
                                        "rich sink flush failed after warm prompt error for node {}: {:?}",
                                        node.id.as_str(),
                                        flush_error
                                    );
                                }
                            }
                            let text = format!("[node {} failed: {:?}]", node.id.as_str(), e);
                            let fail_out = TurnOutcome::Failed(classify_failure(&e));
                            let _ = cleanup_warm_turn(
                                &node.id,
                                turn.cleanup,
                                NodeTurnExit::Error(e),
                                diagnostic.clone(),
                                cleanup_tracker,
                            )
                            .await;
                            settlement?;
                            ctx.observer.record(&ObsEvent::TurnFinished {
                                ctx: &obs_ctx,
                                latency: turn_start.elapsed(),
                                ttft: None,
                                outcome: &fail_out,
                            });
                            ctx.observer.record(&ObsEvent::UsageFinalized {
                                ctx: &obs_ctx,
                                usage: None,
                                fin: UsageFinalization::TurnFinal,
                            });
                            ctx.observer.record(&ObsEvent::NodeFinished {
                                ctx: &node_obs_ctx,
                                outcome: &fail_out,
                            });
                            return Ok(node_run_output(
                                wf_id,
                                node,
                                run_id,
                                ctx,
                                text,
                                false,
                                None,
                                NodeDisposition::Failed,
                                CompletionBodyOrigin::BridgeSyntheticStreamError,
                            )?);
                        }
                    },
                    _ = cancel.cancelled() => {
                        turn.cleanup.arm_exit(&NodeTurnExit::Canceled);
                        if let Some(sink) = &rich_sink {
                            if let Err(flush_error) = sink.flush().await {
                                eprintln!(
                                    "rich sink flush failed after warm prompt-open cancellation for node {}: {:?}",
                                    node.id.as_str(),
                                    flush_error
                                );
                            }
                        }
                        let cleanup = cleanup_warm_turn(
                            &node.id,
                            turn.cleanup,
                            NodeTurnExit::Canceled,
                            diagnostic.clone(),
                            cleanup_tracker,
                        )
                        .await;
                        let (text, outcome) = match cleanup {
                            Ok(()) => (
                                format!("[node {} canceled]", node.id.as_str()),
                                TurnOutcome::Canceled,
                            ),
                            Err(error) => (
                                format!("[node {} cleanup failed: {:?}]", node.id.as_str(), error),
                                TurnOutcome::Failed(classify_failure(&error)),
                            ),
                        };
                        ctx.observer.record(&ObsEvent::TurnFinished {
                            ctx: &obs_ctx,
                            latency: turn_start.elapsed(),
                            ttft: None,
                            outcome: &outcome,
                        });
                        ctx.observer.record(&ObsEvent::UsageFinalized {
                            ctx: &obs_ctx,
                            usage: None,
                            fin: UsageFinalization::TurnFinal,
                        });
                        ctx.observer.record(&ObsEvent::NodeFinished {
                            ctx: &node_obs_ctx,
                            outcome: &outcome,
                        });
                        let disposition = NodeDisposition::from_turn(&outcome);
                        let origin = if matches!(disposition, NodeDisposition::Canceled) {
                            CompletionBodyOrigin::BridgeSyntheticCancellation
                        } else {
                            CompletionBodyOrigin::BridgeSyntheticStreamError
                        };
                        return Ok(node_run_output(
                            wf_id,
                            node,
                            run_id,
                            ctx,
                            text,
                            false,
                            None,
                            disposition,
                            origin,
                        )?);
                    }
                };
                let mut text = String::new();
                let mut ok = true;
                let mut saw_done = false;
                let mut done_stop_cancelled = false;
                let mut prefix_attestation_status = PrefixAttestationStatus::default();
                let mut last_usage: Option<UsageSnapshot> = None;
                let mut exit = loop {
                    tokio::select! {
                        biased;
                        // Prompt ownership already exists here. If a backend item
                        // and workflow cancellation are simultaneously ready, the
                        // concrete backend result wins so a queued AgentFailure can
                        // arm warm-session expiry. A pending stream still yields
                        // immediately to cancellation.
                        item = stream.next() => match item {
                            Some(Ok(Update::Text(t))) => {
                                if ttft_val.is_none() && !t.is_empty() {
                                    ttft_val = Some(turn_start.elapsed());
                                }
                                text.push_str(&t);
                                if cancel.is_cancelled() {
                                    ok = false;
                                    text = format!("[node {} canceled]", node.id.as_str());
                                    break NodeTurnExit::Canceled;
                                }
                            }
                            Some(Ok(Update::FinalAnswer(t))) => {
                                if !t.is_empty() {
                                    terminal_evidence.record_deliverable_final();
                                }
                                if ttft_val.is_none() && !t.is_empty() {
                                    ttft_val = Some(turn_start.elapsed());
                                }
                                text.push_str(&t);
                                if cancel.is_cancelled() {
                                    ok = false;
                                    text = format!("[node {} canceled]", node.id.as_str());
                                    break NodeTurnExit::Canceled;
                                }
                            }
                            Some(Ok(Update::Permission(_))) => {
                                if cancel.is_cancelled() {
                                    ok = false;
                                    text = format!("[node {} canceled]", node.id.as_str());
                                    break NodeTurnExit::Canceled;
                                }
                            }
                            Some(Ok(Update::Usage(mut u))) => {
                                if let Some(previous) = &last_usage {
                                    u.merge_missing_from(previous);
                                }
                                last_usage = Some(u);
                                if cancel.is_cancelled() {
                                    ok = false;
                                    text = format!("[node {} canceled]", node.id.as_str());
                                    break NodeTurnExit::Canceled;
                                }
                            }
                            Some(Ok(Update::Done { stop_reason, prefix_attestation })) => {
                                saw_done = true;
                                prefix_attestation_status = prefix_attestation;
                                if stop_reason == STOP_REASON_CANCELLED {
                                    done_stop_cancelled = true;
                                    ok = false;
                                }
                                break NodeTurnExit::Normal;
                            }
                            Some(Err(e)) => {
                                ok = false;
                                text = format!("[node {} failed: {:?}]", node.id.as_str(), e);
                                break NodeTurnExit::Error(e);
                            }
                            None => {
                                let dropped = stream_dropped_error();
                                ok = false;
                                text = format!("[node {} failed: {:?}]", node.id.as_str(), dropped);
                                break NodeTurnExit::Error(dropped);
                            }
                        },
                        _ = cancel.cancelled() => {
                            ok = false;
                            text = format!("[node {} canceled]", node.id.as_str());
                            break NodeTurnExit::Canceled;
                        }
                    }
                };
                if matches!(&exit, NodeTurnExit::Error(BridgeError::AgentCrashed { .. })) {
                    record_synthetic_failure(
                        &diagnostic,
                        bridge_core::diagnostics::DiagnosticPhase::PromptStream,
                        "workflow.stream.dropped",
                        bridge_core::diagnostics::DiagnosticFailureClass::AgentProcess,
                        format!(
                            "node {} stream ended before terminal Done",
                            node.id.as_str()
                        ),
                        vec!["missing Update::Done".to_string()],
                    )
                    .await;
                }
                if saw_done && ok && text.trim().is_empty() {
                    record_synthetic_failure(
                        &diagnostic,
                        bridge_core::diagnostics::DiagnosticPhase::PromptFinish,
                        "workflow.empty_final",
                        bridge_core::diagnostics::DiagnosticFailureClass::Protocol,
                        format!(
                            "node {} completed with an empty final agent message",
                            node.id.as_str()
                        ),
                        vec!["empty final agent message".to_string()],
                    )
                    .await;
                    ok = false;
                    text = format!(
                        "[node {} failed: {:?}]",
                        node.id.as_str(),
                        BridgeError::EmptyFinal
                    );
                    exit = NodeTurnExit::Error(BridgeError::EmptyFinal);
                }
                // The cleanup owner must learn the terminal state before rich-sink
                // flush, which is a cancellation point. Warm cleanup uses this to
                // make structured-failure expiry sticky if the executor is dropped
                // while the flush is pending.
                turn.cleanup.arm_exit(&exit);
                if let Some(sink) = &rich_sink {
                    if let Err(flush_error) = sink.flush().await {
                        if ok && matches!(&exit, NodeTurnExit::Normal) {
                            ok = false;
                            text = format!(
                                "[node {} rich-flush failed: {:?}]",
                                node.id.as_str(),
                                flush_error
                            );
                            exit = NodeTurnExit::Error(flush_error);
                            turn.cleanup.arm_exit(&exit);
                        } else {
                            eprintln!(
                                "rich sink flush failed after warm node exit for {}: {:?}",
                                node.id.as_str(),
                                flush_error
                            );
                        }
                    }
                }
                // Settle operation-owned cleanup before terminal observability. A
                // teardown failure is primary only when no earlier backend/rich
                // failure already owns the node outcome.
                let empty_final_failure =
                    matches!(&exit, NodeTurnExit::Error(BridgeError::EmptyFinal));
                let had_primary_failure = matches!(&exit, NodeTurnExit::Error(_));
                // Capture the classification facts needed after `exit` is moved
                // into `on_exit_observed` (origin classification below reads them).
                let exit_was_normal = matches!(&exit, NodeTurnExit::Normal);
                let exit_agent_crashed =
                    matches!(&exit, NodeTurnExit::Error(BridgeError::AgentCrashed { .. }));
                let mut primary_error = match &exit {
                    NodeTurnExit::Error(error) => Some(error.clone()),
                    NodeTurnExit::Normal | NodeTurnExit::Canceled => None,
                };
                let mut node_outcome = match &exit {
                    NodeTurnExit::Canceled => TurnOutcome::Canceled,
                    NodeTurnExit::Error(error) => TurnOutcome::Failed(classify_failure(error)),
                    NodeTurnExit::Normal if ok => TurnOutcome::Success,
                    NodeTurnExit::Normal => TurnOutcome::Failed(FailureClass::Other),
                };
                let cleanup_result = cleanup_warm_turn(
                    &node.id,
                    turn.cleanup,
                    exit,
                    diagnostic.clone(),
                    cleanup_tracker,
                )
                .await;
                if let Err(error) = cleanup_result {
                    if !had_primary_failure {
                        ok = false;
                        text = format!("[node {} cleanup failed: {:?}]", node.id.as_str(), error);
                        node_outcome = TurnOutcome::Failed(classify_failure(&error));
                        primary_error = Some(error);
                    }
                    // Otherwise the operation observer recorded bounded teardown
                    // evidence and the earlier backend/rich failure remains primary.
                }

                // Keep whatever usage the agent reported, even if the turn then errored or was
                // cancelled — the tokens were really consumed and belong in the durable footprint.
                // `last_usage` is already `None` when no `Update::Usage` was ever observed.
                ctx.observer.record(&ObsEvent::TurnFinished {
                    ctx: &obs_ctx,
                    latency: turn_start.elapsed(),
                    ttft: ttft_val,
                    outcome: &node_outcome,
                });
                ctx.observer.record(&ObsEvent::UsageFinalized {
                    ctx: &obs_ctx,
                    usage: last_usage.as_ref(),
                    fin: UsageFinalization::TurnFinal,
                });
                ctx.observer.record(&ObsEvent::NodeFinished {
                    ctx: &node_obs_ctx,
                    outcome: &node_outcome,
                });
                let disposition = NodeDisposition::from_turn(&node_outcome);
                let origin = if matches!(node_outcome, TurnOutcome::Canceled) {
                    CompletionBodyOrigin::BridgeSyntheticCancellation
                } else if empty_final_failure {
                    CompletionBodyOrigin::BridgeSyntheticEmptyFinal
                } else if !saw_done {
                    CompletionBodyOrigin::BridgeSyntheticMissingDone
                } else if done_stop_cancelled {
                    CompletionBodyOrigin::BridgeSyntheticCancellation
                } else if ok && exit_was_normal {
                    CompletionBodyOrigin::ModelText
                } else if exit_agent_crashed {
                    CompletionBodyOrigin::BridgeSyntheticMissingDone
                } else {
                    CompletionBodyOrigin::BridgeSyntheticStreamError
                };
                return Ok(NodeRunOutput {
                    text,
                    ok,
                    usage: last_usage,
                    candidate_completion: None,
                    disposition,
                    primary_error,
                    harvest: node_harvest_meta_from_context(
                        obs_ctx.clone(),
                        node,
                        prefix_capability.clone(),
                        prefix_attestation_status,
                        origin,
                    ),
                });
            }
        }
        let rendered = render(&node.prompt_template, vars);
        let mut initial_preflight = None;
        let mut initial_node_context = None;
        if let (Some(local), Some(authority), Some(accounting), Some(cold)) = (
            &self.local_fallback,
            frozen_authority,
            &self.accounting,
            ColdOwnershipV1::affirm(dispatcher),
        ) {
            if let Some(restored) = &local.restored {
                if !Arc::ptr_eq(&local.admitted.run_spec, &authority.run_spec) {
                    return Err(BridgeError::InvalidStateTransition.into());
                }
                accounting
                    .validate_resumed_owner(local.store.as_ref(), &local.task, &authority.run_spec)
                    .await?;
                if authority
                    .run_spec
                    .fallback_chains
                    .as_ref()
                    .is_some_and(|nodes| nodes.contains_key(&node.id))
                {
                    let mut run = restored
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&node.id)
                        .ok_or(BridgeError::InvalidStateTransition)?;
                    run.before_poll = prompt_dispatch.clone();
                    run.observer_key = ctx.observer_key.clone();
                    let registry = self.registry.clone();
                    let entries = local.entries.clone();
                    run.authority_guard = Some(Arc::new(move || {
                        entries.iter().all(|entry| {
                            registry
                                .entry_snapshot(&entry.id)
                                .is_some_and(|now| entry.as_ref() == now.as_ref())
                        })
                    }));
                    let node_obs_ctx = start_node_observation(wf_id, node, run_id, ctx)?;
                    let result = self
                        .run_local_chain(
                            cold,
                            local,
                            &mut run,
                            &rendered,
                            cancel,
                            cleanup_tracker,
                            wf_id,
                            run_id,
                            ctx,
                            diagnostic_factory,
                            prompt_dispatch,
                            preflight_cache,
                            None,
                        )
                        .await;
                    if let Ok(output) = &result {
                        let outcome = match output.disposition {
                            NodeDisposition::Completed => TurnOutcome::Success,
                            NodeDisposition::Canceled => TurnOutcome::Canceled,
                            _ => TurnOutcome::Failed(
                                output
                                    .primary_error
                                    .as_ref()
                                    .map(classify_failure)
                                    .unwrap_or(FailureClass::Other),
                            ),
                        };
                        ctx.observer.record(&ObsEvent::NodeFinished {
                            ctx: &node_obs_ctx,
                            outcome: &outcome,
                        });
                    }
                    return result;
                }
            }
            if local.restored.is_none()
                && accounting.admits_fresh_fallback()
                && Arc::ptr_eq(&local.admitted.run_spec, &authority.run_spec)
            {
                if let Some(chains) = authority
                    .run_spec
                    .fallback_chains
                    .as_ref()
                    .and_then(|nodes| nodes.get(&node.id))
                {
                    initial_node_context = Some(start_node_observation(wf_id, node, run_id, ctx)?);
                    let decision = self
                        .ensure_frozen_preflight(
                            wf_id,
                            node,
                            run_id,
                            ctx,
                            diagnostic_factory,
                            prompt_dispatch,
                            cancel,
                            authority,
                            preflight_cache,
                            cleanup_tracker,
                        )
                        .await;
                    let primary = decision
                        .as_ref()
                        .is_ok_and(|decision| decision.candidate_ordinal == 0);
                    // Consume this exact result in the ordinary attempt path on refusal or
                    // model substitution, even when a clean failure was evicted from the cache.
                    initial_preflight = Some(decision);
                    if primary {
                        if let Some(routing) = FrozenFallbackInvocationV1::freeze(
                            chains.clone(),
                            chains[0].source.clone(),
                        ) {
                            let mut run = WorkflowCandidateRunV1::new(
                                local.store.clone(),
                                local.task.clone(),
                                node.id.clone(),
                                routing,
                            );
                            run.before_poll = prompt_dispatch.clone();
                            run.observer_key = ctx.observer_key.clone();
                            let registry = self.registry.clone();
                            let entries = local.entries.clone();
                            run.authority_guard = Some(Arc::new(move || {
                                entries.iter().all(|entry| {
                                    registry
                                        .entry_snapshot(&entry.id)
                                        .is_some_and(|now| entry.as_ref() == now.as_ref())
                                })
                            }));
                            let node_obs_ctx = initial_node_context.take().unwrap();
                            let result = self
                                .run_local_chain(
                                    cold,
                                    local,
                                    &mut run,
                                    &rendered,
                                    cancel,
                                    cleanup_tracker,
                                    wf_id,
                                    run_id,
                                    ctx,
                                    diagnostic_factory,
                                    prompt_dispatch,
                                    preflight_cache,
                                    initial_preflight.take(),
                                )
                                .await;
                            if let Ok(output) = &result {
                                let outcome = match output.disposition {
                                    NodeDisposition::Completed => TurnOutcome::Success,
                                    NodeDisposition::Canceled => TurnOutcome::Canceled,
                                    _ => TurnOutcome::Failed(
                                        output
                                            .primary_error
                                            .as_ref()
                                            .map(classify_failure)
                                            .unwrap_or(FailureClass::Other),
                                    ),
                                };
                                ctx.observer.record(&ObsEvent::NodeFinished {
                                    ctx: &node_obs_ctx,
                                    outcome: &outcome,
                                });
                            }
                            return result;
                        }
                    }
                }
            }
        }
        self.run_cold_node(
            wf_id,
            node,
            rendered,
            run_id,
            cancel,
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            cleanup_tracker,
            preflight_cache,
            frozen_authority,
            initial_preflight,
            initial_node_context,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_cold_node(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        rendered: String,
        run_id: &str,
        cancel: &CancellationToken,
        ctx: &WorkflowRunContext,
        diagnostic_factory: &Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: &Option<PromptDispatchBarrier>,
        cleanup_tracker: &WorkflowCleanupTracker,
        preflight_cache: &PreflightCache,
        frozen_authority: Option<&FrozenWorkflowAuthority>,
        mut initial_preflight: Option<Result<PreflightDecision, PreflightFailure>>,
        initial_node_context: Option<TurnContext>,
        mut candidate: Option<&mut WorkflowCandidateRunV1>,
    ) -> Result<NodeRunOutput, AccountingFailureV1> {
        let base_session = match SessionId::parse(format!(
            "workflow-{}-{}-{}",
            wf_id,
            node.id.as_str(),
            run_id
        )) {
            Ok(s) => s,
            Err(_) => {
                return Ok(node_run_output(
                    wf_id,
                    node,
                    run_id,
                    ctx,
                    format!("[node {} failed: bad session id]", node.id.as_str()),
                    false,
                    None,
                    NodeDisposition::Failed,
                    CompletionBodyOrigin::BridgeSyntheticStreamError,
                )?)
            }
        };

        enum Attempt {
            Ok {
                text: String,
                usage: Option<UsageSnapshot>,
            },
            Canceled {
                marker: String,
                usage: Option<UsageSnapshot>,
            },
            Fatal {
                text: String,
                usage: Option<UsageSnapshot>,
                failure_class: FailureClass,
                error: Option<BridgeError>,
            },
            Transient {
                err: BridgeError,
                usage: Option<UsageSnapshot>,
                cleanup_allows_retry: bool,
                invalidation: RetryInvalidation,
            },
            EmptyFinal {
                usage: Option<UsageSnapshot>,
            },
        }

        let attempts = node.retry.as_ref().map(|r| r.attempts()).unwrap_or(1);
        let retry_enabled = node.retry.is_some();

        // Emit NodeStarted exactly once before the retry loop.
        let node_obs_ctx = match initial_node_context {
            Some(context) => context,
            None if candidate.is_none() => start_node_observation(wf_id, node, run_id, ctx)?,
            None => node_turn_context(wf_id, node, run_id, ctx, None, None, None, 0)?,
        };

        let (
            mut final_text,
            final_ok,
            final_usage,
            final_node_outcome,
            mut final_harvest,
            mut final_primary_error,
        ) = 'node_loop: {
            let mut attempt = candidate
                .as_ref()
                .map_or(1, |run| run.progress.retries_consumed + 1);
            loop {
                if let Some(run) = candidate.as_deref_mut() {
                    run.failure = None;
                    run.substitutable_preparation = None;
                    run.cleanup_refused = false;
                    run.preparation_substituted = false;
                    run.effects =
                        Arc::new(bridge_core::attempt_activity::ReplayEffectRecorderV1::default());
                    run.observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
                }
                // A preflight already in flight owns its result, including accounting
                // failures concurrent with cancellation. Project it through the ordinary match.
                if cancel.is_cancelled() && initial_preflight.is_none() {
                    break 'node_loop (
                        format!("[node {} canceled]", node.id.as_str()),
                        false,
                        None,
                        TurnOutcome::Canceled,
                        node_harvest_meta(
                            wf_id,
                            node,
                            run_id,
                            ctx,
                            attempt,
                            PrefixAttestationCapability::default(),
                            PrefixAttestationStatus::default(),
                            CompletionBodyOrigin::BridgeSyntheticCancellation,
                        )?,
                        None,
                    );
                }

                let mut session = base_session.clone();
                let candidate_visit_mark = candidate
                    .as_ref()
                    .map_or(0, |run| run.progress.visits.len());
                let cleanup_mark = cleanup_tracker
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .nodes
                    .get(&node.id)
                    .map_or(0, |state| state.observed);
                let should_retry_after_attempt = attempt < attempts;
                let mut obs_ctx_opt: Option<TurnContext> = None;
                let mut turn_started: Option<std::time::Instant> = None;
                let mut ttft_val: Option<std::time::Duration> = None;
                let diagnostic = diagnostic_factory.make(&node.id, attempt);
                let mut attempt_harvest = node_harvest_meta(
                    wf_id,
                    node,
                    run_id,
                    ctx,
                    attempt,
                    PrefixAttestationCapability::default(),
                    PrefixAttestationStatus::default(),
                    CompletionBodyOrigin::BridgeSyntheticStreamError,
                )?;
                let mut prepared = None;
                let mut admitted_selection = None;
                let mut provider_preparation_failure = None;
                let outcome = 'attempt: {
                    // Admission must refuse a completed/repeated visit before even
                    // a preflight provider session can be configured or prompted.
                    if let Some(run) = candidate.as_deref_mut() {
                        if run.authority_guard.as_ref().is_some_and(|guard| !guard()) {
                            return Err(BridgeError::ConfigMismatch {
                                field: "fallback_authority",
                            }
                            .into());
                        }
                        if run.progress.terminal.is_some()
                            || run.progress.visits.last().is_some_and(|visit| {
                                visit.position > run.position
                                    || visit.position == run.position && !run.retry
                            })
                        {
                            return Err(BridgeError::InvalidStateTransition.into());
                        }
                        run.retry = false;
                    }
                    let mut restored_frozen = None;
                    if let Some(run) = candidate.as_deref_mut().filter(|run| run.restored) {
                        let (candidate_prepared, candidate_frozen) = self
                            .prepare_candidate_visit(
                                run,
                                node,
                                frozen_authority.ok_or(BridgeError::InvalidStateTransition)?,
                                None,
                            )
                            .await?;
                        prepared = Some(candidate_prepared);
                        restored_frozen = candidate_frozen;
                    }
                    let (attempt_use, preflight_decision) = if let Some(authority) =
                        frozen_authority
                    {
                        let decision = match match initial_preflight.take() {
                            Some(decision) => decision,
                            None => {
                                self.ensure_frozen_preflight(
                                    wf_id,
                                    node,
                                    run_id,
                                    ctx,
                                    diagnostic_factory,
                                    prompt_dispatch,
                                    cancel,
                                    authority,
                                    preflight_cache,
                                    cleanup_tracker,
                                )
                                .await
                            }
                        } {
                            Ok(decision) => decision,
                            Err(PreflightFailure::Accounting(failure)) => {
                                return Err(failure.settle(prepared.take()).await);
                            }
                            Err(PreflightFailure::Canceled) => {
                                attempt_harvest = node_harvest_meta(
                                    wf_id,
                                    node,
                                    run_id,
                                    ctx,
                                    attempt,
                                    PrefixAttestationCapability::default(),
                                    PrefixAttestationStatus::default(),
                                    CompletionBodyOrigin::BridgeSyntheticCancellation,
                                )?;
                                break 'attempt Attempt::Canceled {
                                    marker: format!("[node {} canceled]", node.id.as_str()),
                                    usage: None,
                                };
                            }
                            Err(PreflightFailure::Hard {
                                message,
                                failure_class,
                                ..
                            }) => {
                                break 'attempt Attempt::Fatal {
                                    text: format!("[node {} failed: {message}]", node.id.as_str()),
                                    usage: None,
                                    failure_class,
                                    error: None,
                                };
                            }
                        };
                        if candidate.is_some() && decision.candidate_ordinal != 0 {
                            break 'attempt Attempt::Fatal {
                                text: format!("[node {} failed: fallback preflight displaced declared selection]", node.id.as_str()),
                                usage: None, failure_class: FailureClass::Other,
                                error: Some(BridgeError::ConfigMismatch { field: "fallback_preflight" }),
                            };
                        }
                        let frozen = match restored_frozen.take() {
                            Some(frozen) => frozen,
                            None => match self.bind_frozen_entry(
                                authority,
                                node,
                                FrozenProviderLogicalSessionV1::Execute {
                                    candidate_ordinal: decision.candidate_ordinal,
                                },
                            ) {
                                Ok(frozen) => frozen,
                                Err(error) => {
                                    break 'attempt Attempt::Fatal {
                                        text: format!(
                                            "[node {} failed: {:?}]",
                                            node.id.as_str(),
                                            error
                                        ),
                                        usage: None,
                                        failure_class: classify_failure(&error),
                                        error: Some(error),
                                    };
                                }
                            },
                        };
                        prepared = if let Some(run) = candidate.as_deref_mut() {
                            match prepared.take() {
                                Some(prepared) => Some(prepared),
                                None => {
                                    let (candidate_prepared, _) = self
                                        .prepare_candidate_visit(
                                            run,
                                            node,
                                            authority,
                                            Some(&frozen),
                                        )
                                        .await?;
                                    Some(candidate_prepared)
                                }
                            }
                        } else {
                            self.prepare_accounting_with_billing(
                                node,
                                "node",
                                &frozen.config,
                                frozen.bound.billing_snapshot(),
                            )
                            .await?
                        };
                        if let Some(run) = candidate.as_ref() {
                            session = SessionId::parse(
                                run.progress
                                    .visits
                                    .last()
                                    .ok_or(BridgeError::InvalidStateTransition)?
                                    .cold_context
                                    .as_str(),
                            )?;
                        }
                        if cancel.is_cancelled() {
                            attempt_harvest.origin =
                                CompletionBodyOrigin::BridgeSyntheticCancellation;
                            break 'attempt Attempt::Canceled {
                                marker: format!("[node {} canceled]", node.id.as_str()),
                                usage: None,
                            };
                        }
                        let resolved = tokio::select! {
                            biased;
                            _ = cancel.cancelled(), if candidate.is_none() => {
                                attempt_harvest = node_harvest_meta(
                                    wf_id,
                                    node,
                                    run_id,
                                    ctx,
                                    attempt,
                                    PrefixAttestationCapability::default(),
                                    PrefixAttestationStatus::default(),
                                    CompletionBodyOrigin::BridgeSyntheticCancellation,
                                )?;
                                break 'attempt Attempt::Canceled {
                                    marker: format!("[node {} canceled]", node.id.as_str()),
                                    usage: None,
                                };
                            }
                            result = self.resolve_frozen_entry(frozen, diagnostic.clone()) => match result {
                                Ok(resolved) => resolved,
                                Err((error, frozen)) => {
                                    if matches!(error, BridgeError::ModelNotAvailable)
                                        || matches!(error, BridgeError::AgentTimedOut)
                                            && !should_retry_after_attempt
                                    {
                                        provider_preparation_failure = Some(error.clone());
                                    }
                                    if retry_enabled && error.is_transient() {
                                        break 'attempt Attempt::Transient {
                                            err: error,
                                            usage: None,
                                            cleanup_allows_retry: true,
                                            invalidation: frozen.into_retry_invalidation(),
                                        };
                                    }
                                    break 'attempt Attempt::Fatal {
                                        text: format!("[node {} failed: {:?}]", node.id.as_str(), error),
                                        usage: None,
                                        failure_class: classify_failure(&error),
                                        error: Some(error),
                                    };
                                }
                            },
                        };
                        (WorkflowAttemptUse::Bound(resolved), decision)
                    } else {
                        // Bind the exact registry generation BEFORE preflight and accounting so
                        // preflight, billing, and node execution all target the same incarnation
                        // (Issue #212).
                        let mut legacy_bound =
                            self.registry.bind_entry_use(&node.agent).map(Arc::new);
                        let missing_bound_agent =
                            legacy_bound.is_none() && self.registry.supports_admitted_resolution();
                        if self.accounting.is_some() {
                            let entry = legacy_bound
                                .as_ref()
                                .map(|b| Arc::clone(&b.entry))
                                .or_else(|| {
                                    (!missing_bound_agent)
                                        .then(|| self.registry.entry_snapshot(&node.agent))
                                        .flatten()
                                });
                            let mut config = entry
                                .as_ref()
                                .map(|entry| node.effective_config(entry))
                                .unwrap_or_default();
                            if let Some(entry) = entry {
                                let decision = match self
                                    .ensure_agent_preflight_bound(
                                        wf_id,
                                        node,
                                        run_id,
                                        ctx,
                                        diagnostic_factory,
                                        prompt_dispatch,
                                        cancel,
                                        entry,
                                        legacy_bound.clone(),
                                        preflight_cache,
                                        cleanup_tracker,
                                    )
                                    .await
                                {
                                    Ok(decision) => {
                                        if let Some(bound) = &mut legacy_bound {
                                            *bound = self.rebind_same_generation(bound);
                                        }
                                        decision
                                    }
                                    Err(PreflightFailure::Accounting(failure)) => {
                                        return Err(failure)
                                    }
                                    Err(PreflightFailure::Canceled) => {
                                        break 'attempt Attempt::Canceled {
                                            marker: format!("[node {} canceled]", node.id.as_str()),
                                            usage: None,
                                        }
                                    }
                                    Err(PreflightFailure::Hard {
                                        message,
                                        failure_class,
                                        ..
                                    }) => {
                                        break 'attempt Attempt::Fatal {
                                            text: message,
                                            usage: None,
                                            failure_class,
                                            error: None,
                                        }
                                    }
                                };
                                admitted_selection = Some((config.clone(), decision.clone()));
                                config.model = decision.selected_model;
                            }
                            let billing_snapshot = legacy_bound
                                .as_ref()
                                .and_then(|bound| bound.billing_snapshot());
                            prepared = self
                                .prepare_accounting_with_billing(
                                    node,
                                    "node",
                                    &config,
                                    billing_snapshot,
                                )
                                .await?;
                        }
                        // Legacy V1 resolution binds the exact generation prepared above when supported.
                        let mut resolved = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                attempt_harvest = node_harvest_meta(
                                    wf_id,
                                    node,
                                    run_id,
                                    ctx,
                                    attempt,
                                    PrefixAttestationCapability::default(),
                                    PrefixAttestationStatus::default(),
                                    CompletionBodyOrigin::BridgeSyntheticCancellation,
                                )?;
                                break 'attempt Attempt::Canceled {
                                    marker: format!("[node {} canceled]", node.id.as_str()),
                                    usage: None,
                                };
                            }
                            result = async {
                                match &legacy_bound {
                                    Some(bound) => {
                                        self.registry
                                            .resolve_bound_entry(bound, diagnostic.clone())
                                            .await
                                    }
                                    None if missing_bound_agent => {
                                        Err(BridgeError::UnknownAgent {
                                            id: node.agent.as_str().into(),
                                        })
                                    }
                                    None => {
                                        self.registry
                                            .resolve_observed(&node.agent, diagnostic.clone())
                                            .await
                                    }
                                }
                            } => match result {
                                Ok(resolved) => resolved,
                                Err(error) => {
                                    if retry_enabled && error.is_transient() {
                                        let invalidation = match legacy_bound.clone() {
                                            Some(bound) => RetryInvalidation::LegacyBound(bound),
                                            None => RetryInvalidation::Legacy(node.agent.clone()),
                                        };
                                        break 'attempt Attempt::Transient {
                                            err: error,
                                            usage: None,
                                            cleanup_allows_retry: true,
                                            invalidation,
                                        };
                                    }
                                    break 'attempt Attempt::Fatal {
                                        text: format!("[node {} failed: {:?}]", node.id.as_str(), error),
                                        usage: None,
                                        failure_class: classify_failure(&error),
                                        error: Some(error),
                                    };
                                }
                            },
                        };
                        let preflight_ran_after_resolve = admitted_selection.is_none();
                        let decision = match admitted_selection.take() {
                            Some((config, decision))
                                if config == node.effective_config(&resolved.entry)
                                    && self.registry.entry_snapshot(&node.agent).is_none_or(
                                        |live| config == node.effective_config(&live),
                                    ) =>
                            {
                                decision
                            }
                            Some(_) => {
                                let error = BridgeError::ConfigMismatch {
                                    field: "accounting_selection",
                                };
                                break 'attempt Attempt::Fatal {
                                    text: format!("[node {} failed: {error:?}]", node.id.as_str()),
                                    usage: None,
                                    failure_class: classify_failure(&error),
                                    error: Some(error),
                                };
                            }
                            None => match self
                                .ensure_agent_preflight_bound(
                                    wf_id,
                                    node,
                                    run_id,
                                    ctx,
                                    diagnostic_factory,
                                    prompt_dispatch,
                                    cancel,
                                    resolved.entry.clone(),
                                    legacy_bound.clone(),
                                    preflight_cache,
                                    cleanup_tracker,
                                )
                                .await
                            {
                                Ok(decision) => {
                                    if let Some(bound) = &mut legacy_bound {
                                        *bound = self.rebind_same_generation(bound);
                                    }
                                    decision
                                }
                                Err(PreflightFailure::Accounting(failure)) => return Err(failure),
                                Err(PreflightFailure::Canceled) => {
                                    attempt_harvest = node_harvest_meta(
                                        wf_id,
                                        node,
                                        run_id,
                                        ctx,
                                        attempt,
                                        PrefixAttestationCapability::default(),
                                        PrefixAttestationStatus::default(),
                                        CompletionBodyOrigin::BridgeSyntheticCancellation,
                                    )?;
                                    break 'attempt Attempt::Canceled {
                                        marker: format!("[node {} canceled]", node.id.as_str()),
                                        usage: None,
                                    };
                                }
                                Err(PreflightFailure::Hard {
                                    message,
                                    failure_class,
                                    ..
                                }) => {
                                    break 'attempt Attempt::Fatal {
                                        text: format!(
                                            "[node {} failed: {message}]",
                                            node.id.as_str()
                                        ),
                                        usage: None,
                                        failure_class,
                                        error: None,
                                    };
                                }
                            },
                        };
                        if preflight_ran_after_resolve && decision.substituted_from.is_some() {
                            resolved = match match &legacy_bound {
                                Some(bound) => {
                                    self.registry
                                        .resolve_bound_entry(bound, diagnostic.clone())
                                        .await
                                }
                                None => {
                                    self.registry
                                        .resolve_observed(&node.agent, diagnostic.clone())
                                        .await
                                }
                            } {
                                Ok(resolved) => resolved,
                                Err(error) => {
                                    break 'attempt Attempt::Fatal {
                                        text: format!(
                                            "[node {} failed after preflight: {:?}]",
                                            node.id.as_str(),
                                            error
                                        ),
                                        usage: None,
                                        failure_class: classify_failure(&error),
                                        error: Some(error),
                                    };
                                }
                            };
                        }
                        let mut config = node.effective_config(&resolved.entry);
                        config.model = decision.selected_model.clone();
                        (
                            WorkflowAttemptUse::Legacy {
                                resolved,
                                config,
                                bound: legacy_bound,
                            },
                            decision,
                        )
                    };
                    if candidate.is_some() && cancel.is_cancelled() {
                        cleanup_tracker.record_checkout(&node.id, &session, attempt_use.backend());
                        let cleanup = preserve_then_cleanup_cold_session(
                            &node.id,
                            attempt_use.backend(),
                            &session,
                            &diagnostic,
                            ColdCleanupAction::Forget,
                            cleanup_tracker,
                            ColdExitV1::Cancellation,
                        )
                        .await;
                        match cleanup {
                            Ok(_) => {
                                attempt_harvest.origin =
                                    CompletionBodyOrigin::BridgeSyntheticCancellation;
                                break 'attempt Attempt::Canceled {
                                    marker: format!("[node {} canceled]", node.id.as_str()),
                                    usage: None,
                                };
                            }
                            Err(error) => {
                                break 'attempt Attempt::Fatal {
                                    text: format!(
                                        "[node {} cleanup failed: {:?}]",
                                        node.id.as_str(),
                                        error
                                    ),
                                    usage: None,
                                    failure_class: classify_failure(&error),
                                    error: Some(error),
                                }
                            }
                        }
                    }
                    let eff = attempt_use.config().clone();
                    if !accounting_selection_matches(&prepared, Some(attempt_use.selection())) {
                        let error = BridgeError::ConfigMismatch {
                            field: "accounting_selection",
                        };
                        break 'attempt Attempt::Fatal {
                            text: format!("[node {} failed: {error:?}]", node.id.as_str()),
                            usage: None,
                            failure_class: classify_failure(&error),
                            error: Some(error),
                        };
                    }
                    let obs_model = eff.model.clone();
                    let obs_effort = eff
                        .effort
                        .as_ref()
                        .map(|e| format!("{e:?}").to_ascii_lowercase());
                    let obs_mode = eff.mode.clone();
                    let mut obs_ctx_here = node_turn_context(
                        wf_id, node, run_id, ctx, obs_model, obs_effort, obs_mode, attempt,
                    )?;
                    if let Some(run) = candidate.as_ref() {
                        obs_ctx_here.session_id = ContextId::parse(session.as_str())?;
                        obs_ctx_here.attempt = run.progress.visits.len() as u32;
                    }
                    // NodeStarted was emitted before the loop; only emit TurnStarted here.
                    ctx.observer
                        .record(&ObsEvent::TurnStarted { ctx: &obs_ctx_here });
                    obs_ctx_opt = Some(obs_ctx_here);
                    turn_started = Some(std::time::Instant::now());
                    if preflight_decision.substituted_from.is_some() {
                        tracing::debug!(
                            node = node.id.as_str(),
                            agent = node.agent.as_str(),
                            model = %model_label(preflight_decision.selected_model.as_deref()),
                            "workflow node using preflight-selected fallback model"
                        );
                    }
                    if candidate.is_some() {
                        cleanup_tracker.record_checkout(&node.id, &session, attempt_use.backend());
                    }
                    if let Err(e) = attempt_use
                        .configure_session(&session, ctx.session_cwd.clone())
                        .await
                    {
                        if matches!(e, BridgeError::ModelNotAvailable)
                            || matches!(e, BridgeError::AgentTimedOut)
                                && !should_retry_after_attempt
                        {
                            provider_preparation_failure = Some(e.clone());
                        }
                        if retry_enabled && e.is_transient() {
                            let action = if should_retry_after_attempt {
                                ColdCleanupAction::Release
                            } else {
                                ColdCleanupAction::Forget
                            };
                            let cleanup_allows_retry = matches!(
                                preserve_then_cleanup_cold_session(
                                    &node.id,
                                    attempt_use.backend(),
                                    &session,
                                    &diagnostic,
                                    action,
                                    cleanup_tracker,
                                    // R2f1b non-success cold exit (repair RC): configure failed transiently; the attempt will retry.
                                    ColdExitV1::Failure,
                                )
                                .await,
                                Ok(BackendCleanupDispositionV1::Complete)
                            );
                            break 'attempt Attempt::Transient {
                                err: e,
                                usage: None,
                                cleanup_allows_retry,
                                invalidation: attempt_use.into_retry_invalidation(&node.agent),
                            };
                        }
                        let _ = preserve_then_cleanup_cold_session(
                            &node.id,
                            attempt_use.backend(),
                            &session,
                            &diagnostic,
                            ColdCleanupAction::Forget,
                            cleanup_tracker,
                            // R2f1b non-success cold exit (repair RC): configure failed fatally.
                            ColdExitV1::Failure,
                        )
                        .await;
                        break 'attempt Attempt::Fatal {
                            text: format!("[node {} failed: configure {:?}]", node.id.as_str(), e),
                            usage: None,
                            failure_class: classify_failure(&e),
                            error: Some(e),
                        };
                    }
                    // ENUMERATED CHECKOUT SITE (node loop). A successful configure is the moment a
                    // worktree-backed session's checkout exists; recording it here — not at the
                    // node's terminal — is what makes the post-loop pass reach checkouts whose
                    // node failed, was cancelled, or had its session torn down by a context-free
                    // entry mid-run (P6). The backend answers `NoCheckoutUnderCustody` for every
                    // session that owns no custody-governed checkout, so V2 is unaffected.
                    cleanup_tracker.record_checkout(&node.id, &session, attempt_use.backend());
                    if cancel.is_cancelled() {
                        match preserve_then_cleanup_cold_session(
                            &node.id,
                            attempt_use.backend(),
                            &session,
                            &diagnostic,
                            ColdCleanupAction::Forget,
                            cleanup_tracker,
                            // R2f1b non-success cold exit (repair RC): cancelled after a successful configure, before the prompt.
                            ColdExitV1::Cancellation,
                        )
                        .await
                        {
                            Ok(_) => {
                                attempt_harvest = node_harvest_meta(
                                    wf_id,
                                    node,
                                    run_id,
                                    ctx,
                                    attempt,
                                    PrefixAttestationCapability::default(),
                                    PrefixAttestationStatus::default(),
                                    CompletionBodyOrigin::BridgeSyntheticCancellation,
                                )?;
                                break 'attempt Attempt::Canceled {
                                    marker: format!("[node {} canceled]", node.id.as_str()),
                                    usage: None,
                                };
                            }
                            Err(error) => {
                                break 'attempt Attempt::Fatal {
                                    text: format!(
                                        "[node {} cleanup failed: {:?}]",
                                        node.id.as_str(),
                                        error
                                    ),
                                    usage: None,
                                    failure_class: classify_failure(&error),
                                    error: Some(error),
                                };
                            }
                        }
                    }
                    // prompt, with cancel
                    let prefix_capability = attempt_use.backend().prefix_attestation_capability();
                    let node_harvest_mode = node.harvest_sanitization.unwrap_or_default();
                    let prefix_attestation_request = match prefix_attestation_request_for_capability(
                        node_harvest_mode,
                        &prefix_capability,
                    ) {
                        Ok(request) => request,
                        Err(e) => {
                            let _ = preserve_then_cleanup_cold_session(
                                &node.id,
                                attempt_use.backend(),
                                &session,
                                &diagnostic,
                                ColdCleanupAction::Forget,
                                cleanup_tracker,
                                // R2f1b non-success cold exit (repair RC): the prefix-attestation request could not be built.
                                ColdExitV1::Failure,
                            )
                            .await;
                            break 'attempt Attempt::Fatal {
                                text: format!("[node {} failed: {:?}]", node.id.as_str(), e),
                                usage: None,
                                failure_class: classify_failure(&e),
                                error: Some(e),
                            };
                        }
                    };
                    // The per-attempt context was stashed into `obs_ctx_opt`
                    // just above; borrow it back for the turn identifiers.
                    let obs_ctx_ref = obs_ctx_opt
                        .as_ref()
                        .expect("turn context is stashed before the prompt is dispatched");
                    attempt_use
                        .backend()
                        .configure_turn(
                            &session,
                            TurnMeta {
                                context_id: obs_ctx_ref.session_id.clone(),
                                generation: u64::from(attempt),
                                op: OperationId::parse(format!(
                                    "workflow-{}-{attempt}",
                                    node.id.as_str()
                                ))
                                .expect("workflow operation id is nonempty"),
                                turn_id: obs_ctx_ref.turn_id.clone(),
                                requested_mode: node_harvest_mode,
                                prefix_attestation_request: prefix_attestation_request.clone(),
                                liveness: observed_workflow_turn_liveness_v1(
                                    frozen_authority.map(|authority| &authority.run_spec.controls),
                                    ctx,
                                ),
                            },
                        )
                        .await;
                    if candidate.is_some() {
                        attempt_harvest = node_harvest_meta_from_context(
                            obs_ctx_ref.clone(),
                            node,
                            prefix_capability.clone(),
                            PrefixAttestationStatus::default(),
                            CompletionBodyOrigin::BridgeSyntheticStreamError,
                        );
                    }
                    let mut prompt_parts = candidate
                        .as_ref()
                        .and_then(|run| run.parts.clone())
                        .unwrap_or_else(|| {
                            vec![Part {
                                text: rendered.clone(),
                            }]
                        });
                    bridge_core::attestation::append_attestation_contract_to_last_part(
                        &mut prompt_parts,
                        &prefix_capability,
                        &prefix_attestation_request,
                    );
                    let rich_sink = candidate
                        .as_ref()
                        .and_then(|run| run.observers.as_ref())
                        .and_then(|obs| obs.rich.clone())
                        .or_else(|| {
                            ctx.make_rich_sink
                                .as_ref()
                                .map(|factory| factory.make(&node.id))
                        });
                    let activity = rich_sink
                        .as_ref()
                        .and_then(|sink| sink.attempt_recorder())
                        .or_else(|| {
                            candidate
                                .as_ref()
                                .and_then(|run| run.observers.as_ref())
                                .map(|observers| observers.activity.clone())
                        })
                        .unwrap_or_else(|| {
                            Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder)
                        });
                    let effects =
                        Arc::new(bridge_core::attempt_activity::ReplayEffectRecorderV1::default());
                    if let Some(run) = candidate.as_deref_mut() {
                        run.effects = effects.clone();
                    }
                    let activity: Arc<dyn bridge_core::attempt_activity::AttemptRecorder> =
                        if candidate.is_some() {
                            Arc::new(CandidateActivityV1 {
                                ordinary: activity,
                                effects: effects.clone(),
                            })
                        } else {
                            activity
                        };
                    let (mut stream, terminal_evidence) = tokio::select! {
                        biased;
                        s = async {
                            if let Some(barrier) = prompt_dispatch.as_ref().filter(|_| candidate.is_none()) {
                                barrier().await;
                            }
                            let terminal_evidence = match rich_sink.as_ref() {
                                Some(sink) => sink
                                    .terminal_evidence_for_turn(
                                        attempt_use.backend().terminal_evidence_capability(),
                                        u64::from(attempt),
                                        session.as_str(),
                                        obs_ctx_ref.turn_id.as_str(),
                                    )?
                                    .unwrap_or_else(|| {
                                        Arc::new(
                                            bridge_core::terminal_evidence::SharedTurnEvidence::unsupported(),
                                        )
                                    }),
                                None => Arc::new(
                                    bridge_core::terminal_evidence::SharedTurnEvidence::unsupported(),
                                ),
                            };
                            let observers = BackendObservers::new(diagnostic.clone(), rich_sink.clone())
                                .with_attempt_telemetry(activity.clone(), terminal_evidence.clone());
                            let stream = if let Some(run) = candidate.as_deref_mut() {
                                self.prompt_candidate_turn(run, attempt_use.backend(), &mut prepared,
                                    &session, prompt_parts, observers, cancel).await
                            } else { prompt_accounted_turn(attempt_use.backend(), &mut prepared,
                                Some(attempt_use.selection()), &session, prompt_parts, observers).await }?;
                            Ok::<_, BridgeError>((stream, terminal_evidence))
                        } => match s {
                            Ok(s) => s,
                            Err(e) => {
                                if let Some(sink) = &rich_sink {
                                    if let Err(flush_err) = sink.flush().await {
                                        eprintln!(
                                            "rich sink flush failed after prompt error for node {}: {:?}",
                                            node.id.as_str(),
                                            flush_err
                                        );
                                    }
                                }
                                if candidate.as_ref().is_some_and(|run| run.restored
                                    && !run.observed.load(std::sync::atomic::Ordering::Acquire))
                                    && cancel.is_cancelled() && e == BridgeError::SessionExpired
                                {
                                    let cleanup = preserve_then_cleanup_cold_session(
                                        &node.id, attempt_use.backend(), &session, &diagnostic,
                                        ColdCleanupAction::Forget, cleanup_tracker,
                                        ColdExitV1::Cancellation,
                                    ).await;
                                    if let Err(error) = cleanup {
                                        break 'attempt Attempt::Fatal {
                                            text: format!("[node {} cleanup failed: {error:?}]", node.id.as_str()),
                                            usage: None, failure_class: classify_failure(&error),
                                            error: Some(error),
                                        };
                                    }
                                    attempt_harvest.origin = CompletionBodyOrigin::BridgeSyntheticCancellation;
                                    break 'attempt Attempt::Canceled {
                                        marker: format!("[node {} canceled]", node.id.as_str()), usage: None,
                                    };
                                }
                                if retry_enabled && e.is_transient()
                                    && candidate.as_ref().and_then(|run| run.failure.as_ref())
                                        .is_none_or(|failure| failure.persistence.is_none()) {

                                    let action = if should_retry_after_attempt {
                                        ColdCleanupAction::Release
                                    } else {
                                        ColdCleanupAction::Forget
                                    };
                                    let cleanup_allows_retry = matches!(
                                        preserve_then_cleanup_cold_session(
                                        &node.id,
                                        attempt_use.backend(),
                                        &session,
                                        &diagnostic,
                                        action,
                                        cleanup_tracker,
                                        // R2f1b non-success cold exit (repair RC): prompt failed transiently; the attempt will retry.
                                        ColdExitV1::Failure,
                                    )
                                        .await,
                                        Ok(BackendCleanupDispositionV1::Complete)
                                    );
                                    break 'attempt Attempt::Transient {
                                        err: e,
                                        usage: None,
                                        cleanup_allows_retry,
                                        invalidation: attempt_use
                                            .into_retry_invalidation(&node.agent),
                                    };
                                }
                                let _ = preserve_then_cleanup_cold_session(
                                    &node.id,
                                    attempt_use.backend(),
                                    &session,
                                    &diagnostic,
                                    ColdCleanupAction::Forget,
                                    cleanup_tracker,
                                    // R2f1b non-success cold exit (repair RC): prompt failed fatally.
                                    ColdExitV1::Failure,
                                )
                                .await;
                                break 'attempt Attempt::Fatal {
                                    text: match &e {
                                        BridgeError::BudgetRefused { .. } => format!("[node {} failed: {}]", node.id.as_str(), e.client_message()),
                                        _ => format!("[node {} failed: {:?}]", node.id.as_str(), e),
                                    },
                                    usage: None,
                                    failure_class: classify_failure(&e),
                                    error: Some(e),
                                };
                            }
                        },
                        _ = cancel.cancelled() => {
                            if let Some(sink) = &rich_sink {
                                if let Err(flush_error) = sink.flush().await {
                                    eprintln!(
                                        "rich sink flush failed after cold prompt-open cancellation for node {}: {:?}",
                                        node.id.as_str(),
                                        flush_error
                                    );
                                }
                            }
                            // The prompt future may have crossed the provider's
                            // acceptance boundary before yielding its stream. A
                            // workflow cancel must therefore request backend
                            // cancellation even while prompt-open is pending,
                            // then settle the session teardown before projecting
                            // a terminal outcome.
                            // ENUMERATED BARRIER SITE (cold prompt-open cancellation).
                            preserve_checkout_before_signal(
                                attempt_use.backend(),
                                &node.id,
                                &session,
                                ColdExitV1::Cancellation,
                            )
                            .await;
                            let cancel_error = attempt_use
                                .backend()
                                .cancel_observed(&session, diagnostic.clone())
                                .await
                                .err();
                            let cleanup_error = cleanup_cold_session(
                                &node.id,
                                attempt_use.backend(),
                                &session,
                                &diagnostic,
                                ColdCleanupAction::Forget,
                                cleanup_tracker,
                            )
                            .await
                            .err();
                            match cancel_error.or(cleanup_error) {
                                Some(error) => {
                                    break 'attempt Attempt::Fatal {
                                        text: format!(
                                            "[node {} cleanup failed: {:?}]",
                                            node.id.as_str(),
                                            error
                                        ),
                                        usage: None,
                                        failure_class: classify_failure(&error),
                                        error: Some(error),
                                    };
                                }
                                None => {
                                    attempt_harvest = node_harvest_meta_from_context(
                                        obs_ctx_ref.clone(),
                                        node,
                                        prefix_capability.clone(),
                                        PrefixAttestationStatus::default(),
                                        CompletionBodyOrigin::BridgeSyntheticCancellation,
                                    );
                                    break 'attempt Attempt::Canceled {
                                        marker: format!("[node {} canceled]", node.id.as_str()),
                                        usage: None,
                                    };
                                }
                            }
                        }
                    };
                    let mut text = String::new();
                    let mut ok = true;
                    let mut canceled_during_drain = false;
                    let mut saw_done = false;
                    let mut done_stop_cancelled = false;
                    let mut prefix_attestation_status = PrefixAttestationStatus::default();
                    let mut last_usage: Option<UsageSnapshot> = None;
                    let mut err: Option<BridgeError> = None;
                    loop {
                        tokio::select! {
                            biased;
                            item = stream.next() => match item {
                                Some(Ok(Update::Text(t))) => {
                                    bridge_core::attempt_activity::AttemptRecorder::record(effects.as_ref(), AttemptPhase::Provider, ActivityReason::MessageDelta, 1);
                                    if ttft_val.is_none() && !t.is_empty() {
                                        if let Some(start) = turn_started {
                                            ttft_val = Some(start.elapsed());
                                        }
                                    }
                                    text.push_str(&t);
                                    if cancel.is_cancelled() {
                                        canceled_during_drain = true;
                                        ok = false;
                                        text = format!("[node {} canceled]", node.id.as_str());
                                        break;
                                    }
                                }
                                Some(Ok(Update::FinalAnswer(t))) => {
                                    bridge_core::attempt_activity::AttemptRecorder::record(effects.as_ref(), AttemptPhase::Provider, ActivityReason::MessageDelta, 1);
                                    if !t.is_empty() {
                                        terminal_evidence.record_deliverable_final();
                                    }
                                    if ttft_val.is_none() && !t.is_empty() {
                                        if let Some(start) = turn_started {
                                            ttft_val = Some(start.elapsed());
                                        }
                                    }
                                    text.push_str(&t);
                                    if cancel.is_cancelled() {
                                        canceled_during_drain = true;
                                        ok = false;
                                        text = format!("[node {} canceled]", node.id.as_str());
                                        break;
                                    }
                                }
                                Some(Ok(Update::Permission(_))) => {
                                    bridge_core::attempt_activity::AttemptRecorder::record(effects.as_ref(), AttemptPhase::Provider, ActivityReason::MessageDelta, 1);
                                    if cancel.is_cancelled() {
                                        canceled_during_drain = true;
                                        ok = false;
                                        text = format!("[node {} canceled]", node.id.as_str());
                                        break;
                                    }
                                }
                                Some(Ok(Update::Usage(mut u))) => {
                                    if let Some(previous) = &last_usage {
                                        u.merge_missing_from(previous);
                                    }
                                    last_usage = Some(u);
                                    if cancel.is_cancelled() {
                                        canceled_during_drain = true;
                                        ok = false;
                                        text = format!("[node {} canceled]", node.id.as_str());
                                        break;
                                    }
                                }
                                Some(Ok(Update::Done { stop_reason, prefix_attestation })) => {
                                    saw_done = true;
                                    prefix_attestation_status = prefix_attestation;
                                    if stop_reason == STOP_REASON_CANCELLED {
                                        done_stop_cancelled = true;
                                        ok = false;
                                    }
                                    break;
                                }
                                Some(Err(e)) => {
                                    ok = false;
                                    text = format!(
                                        "[node {} failed: {:?}]",
                                        node.id.as_str(),
                                        e
                                    );
                                    err = Some(e);
                                    break;
                                }
                                None => {
                                    let dropped = stream_dropped_error();
                                    ok = false;
                                    text = format!(
                                        "[node {} failed: {:?}]",
                                        node.id.as_str(),
                                        dropped
                                    );
                                    err = Some(dropped);
                                    break;
                                }
                            },
                            _ = cancel.cancelled() => {
                                canceled_during_drain = true;
                                ok = false;
                                text = format!("[node {} canceled]", node.id.as_str());
                                break;
                            }
                        }
                    }
                    let cancel_error = if canceled_during_drain {
                        // ENUMERATED BARRIER SITE (cold drain cancellation).
                        preserve_checkout_before_signal(
                            attempt_use.backend(),
                            &node.id,
                            &session,
                            ColdExitV1::Cancellation,
                        )
                        .await;
                        attempt_use
                            .backend()
                            .cancel_observed(&session, diagnostic.clone())
                            .await
                            .err()
                    } else {
                        None
                    };
                    // Keep whatever usage the agent reported, even on error/cancel (see the warm path):
                    // `last_usage` is `None` only when no `Update::Usage` was ever observed.
                    let mut usage = last_usage;
                    if let Some(sink) = &rich_sink {
                        if let Err(e) = sink.flush().await {
                            if !ok {
                                let exit = if canceled_during_drain {
                                    "node cancellation"
                                } else {
                                    "node failure"
                                };
                                eprintln!(
                                    "rich sink flush failed after {exit} for node {}: {:?}",
                                    node.id.as_str(),
                                    e
                                );
                                usage = None;
                            } else {
                                // ENUMERATED BARRIER SITE (rich-flush failure). The one cold exit
                                // that destroys the session with NO preceding `cancel_observed`,
                                // so the flight's own barrier would be the first and only one —
                                // and this is a node FAILURE, not a cancellation, which only the
                                // caller knows.
                                preserve_checkout_before_signal(
                                    attempt_use.backend(),
                                    &node.id,
                                    &session,
                                    ColdExitV1::Failure,
                                )
                                .await;
                                let _ = cleanup_cold_session(
                                    &node.id,
                                    attempt_use.backend(),
                                    &session,
                                    &diagnostic,
                                    ColdCleanupAction::Forget,
                                    cleanup_tracker,
                                )
                                .await;
                                attempt_harvest = node_harvest_meta_from_context(
                                    obs_ctx_ref.clone(),
                                    node,
                                    prefix_capability.clone(),
                                    prefix_attestation_status.clone(),
                                    CompletionBodyOrigin::BridgeSyntheticStreamError,
                                );
                                break 'attempt Attempt::Fatal {
                                    text: format!(
                                        "[node {} rich-flush failed: {:?}]",
                                        node.id.as_str(),
                                        e
                                    ),
                                    usage: None,
                                    failure_class: FailureClass::Other,
                                    error: Some(e),
                                };
                            }
                        }
                    }
                    if canceled_during_drain {
                        let cleanup_error = cleanup_cold_session(
                            &node.id,
                            attempt_use.backend(),
                            &session,
                            &diagnostic,
                            ColdCleanupAction::Forget,
                            cleanup_tracker,
                        )
                        .await
                        .err();
                        match cancel_error.or(cleanup_error) {
                            Some(error) => {
                                attempt_harvest = node_harvest_meta_from_context(
                                    obs_ctx_ref.clone(),
                                    node,
                                    prefix_capability.clone(),
                                    prefix_attestation_status.clone(),
                                    CompletionBodyOrigin::BridgeSyntheticStreamError,
                                );
                                break 'attempt Attempt::Fatal {
                                    text: format!(
                                        "[node {} cleanup failed: {:?}]",
                                        node.id.as_str(),
                                        error
                                    ),
                                    usage,
                                    failure_class: classify_failure(&error),
                                    error: Some(error),
                                };
                            }
                            None => {
                                attempt_harvest = node_harvest_meta_from_context(
                                    obs_ctx_ref.clone(),
                                    node,
                                    prefix_capability.clone(),
                                    prefix_attestation_status.clone(),
                                    CompletionBodyOrigin::BridgeSyntheticCancellation,
                                );
                                break 'attempt Attempt::Canceled {
                                    marker: text,
                                    usage,
                                };
                            }
                        }
                    }
                    if matches!(err, Some(BridgeError::AgentCrashed { .. })) {
                        record_synthetic_failure(
                            &diagnostic,
                            bridge_core::diagnostics::DiagnosticPhase::PromptStream,
                            "workflow.stream.dropped",
                            bridge_core::diagnostics::DiagnosticFailureClass::AgentProcess,
                            format!(
                                "node {} stream ended before terminal Done",
                                node.id.as_str()
                            ),
                            vec!["missing Update::Done".to_string()],
                        )
                        .await;
                    }
                    if saw_done && ok && text.trim().is_empty() {
                        record_synthetic_failure(
                            &diagnostic,
                            bridge_core::diagnostics::DiagnosticPhase::PromptFinish,
                            "workflow.empty_final",
                            bridge_core::diagnostics::DiagnosticFailureClass::Protocol,
                            format!(
                                "node {} completed with an empty final agent message",
                                node.id.as_str()
                            ),
                            vec!["empty final agent message".to_string()],
                        )
                        .await;
                        let _ = preserve_then_cleanup_cold_session(
                            &node.id,
                            attempt_use.backend(),
                            &session,
                            &diagnostic,
                            ColdCleanupAction::Forget,
                            cleanup_tracker,
                            // R2f1b non-success cold exit (repair RC): the node produced an empty final message.
                            ColdExitV1::Failure,
                        )
                        .await;
                        attempt_harvest = node_harvest_meta_from_context(
                            obs_ctx_ref.clone(),
                            node,
                            prefix_capability.clone(),
                            prefix_attestation_status.clone(),
                            CompletionBodyOrigin::BridgeSyntheticEmptyFinal,
                        );
                        break 'attempt Attempt::EmptyFinal { usage };
                    }
                    if let Some(e) = err {
                        if retry_enabled && e.is_transient() {
                            let action = if should_retry_after_attempt {
                                ColdCleanupAction::Release
                            } else {
                                ColdCleanupAction::Forget
                            };
                            let cleanup_allows_retry = matches!(
                                preserve_then_cleanup_cold_session(
                                    &node.id,
                                    attempt_use.backend(),
                                    &session,
                                    &diagnostic,
                                    action,
                                    cleanup_tracker,
                                    // R2f1b non-success cold exit (repair RC): the stream failed transiently; the attempt will retry.
                                    ColdExitV1::Failure,
                                )
                                .await,
                                Ok(BackendCleanupDispositionV1::Complete)
                            );
                            break 'attempt Attempt::Transient {
                                err: e,
                                usage,
                                cleanup_allows_retry,
                                invalidation: attempt_use.into_retry_invalidation(&node.agent),
                            };
                        }
                        let fc = classify_failure(&e);
                        let _ = preserve_then_cleanup_cold_session(
                            &node.id,
                            attempt_use.backend(),
                            &session,
                            &diagnostic,
                            ColdCleanupAction::Forget,
                            cleanup_tracker,
                            // R2f1b non-success cold exit (repair RC): the stream failed fatally.
                            ColdExitV1::Failure,
                        )
                        .await;
                        let origin = if matches!(&e, BridgeError::AgentCrashed { .. }) {
                            CompletionBodyOrigin::BridgeSyntheticMissingDone
                        } else {
                            CompletionBodyOrigin::BridgeSyntheticStreamError
                        };
                        attempt_harvest = node_harvest_meta_from_context(
                            obs_ctx_ref.clone(),
                            node,
                            prefix_capability.clone(),
                            prefix_attestation_status.clone(),
                            origin,
                        );
                        break 'attempt Attempt::Fatal {
                            text,
                            usage,
                            failure_class: fc,
                            error: Some(e),
                        };
                    }
                    // The one cold teardown SHARED by success and failure (repair RC), which is
                    // why the exit is computed rather than named: `ok` distinguishes them, and
                    // `done_stop_cancelled` further separates an agent-reported cancellation from
                    // a stream failure. Success arms NOTHING — §5.1 keeps a node-local success out
                    // of the checkout-disposition decision entirely.
                    let exit = if ok {
                        ColdExitV1::Success
                    } else if done_stop_cancelled {
                        ColdExitV1::Cancellation
                    } else {
                        ColdExitV1::Failure
                    };
                    let cleanup = preserve_then_cleanup_cold_session(
                        &node.id,
                        attempt_use.backend(),
                        &session,
                        &diagnostic,
                        ColdCleanupAction::Forget,
                        cleanup_tracker,
                        exit,
                    )
                    .await;
                    if ok {
                        match cleanup {
                            Ok(_) => {
                                attempt_harvest = node_harvest_meta_from_context(
                                    obs_ctx_ref.clone(),
                                    node,
                                    prefix_capability.clone(),
                                    prefix_attestation_status.clone(),
                                    CompletionBodyOrigin::ModelText,
                                );
                                Attempt::Ok { text, usage }
                            }
                            Err(error) => {
                                attempt_harvest = node_harvest_meta_from_context(
                                    obs_ctx_ref.clone(),
                                    node,
                                    prefix_capability.clone(),
                                    prefix_attestation_status.clone(),
                                    CompletionBodyOrigin::BridgeSyntheticStreamError,
                                );
                                Attempt::Fatal {
                                    text: format!(
                                        "[node {} cleanup failed: {:?}]",
                                        node.id.as_str(),
                                        error
                                    ),
                                    usage,
                                    failure_class: classify_failure(&error),
                                    error: Some(error),
                                }
                            }
                        }
                    } else {
                        let origin = if done_stop_cancelled {
                            CompletionBodyOrigin::BridgeSyntheticCancellation
                        } else {
                            CompletionBodyOrigin::BridgeSyntheticStreamError
                        };
                        attempt_harvest = node_harvest_meta_from_context(
                            obs_ctx_ref.clone(),
                            node,
                            prefix_capability.clone(),
                            prefix_attestation_status.clone(),
                            origin,
                        );
                        Attempt::Fatal {
                            text,
                            usage,
                            failure_class: FailureClass::Other,
                            error: None,
                        }
                    }
                };

                if prepared.is_some() {
                    let original = match &outcome {
                        Attempt::Transient { err, .. } => err.clone(),
                        Attempt::Fatal {
                            error: Some(error), ..
                        } => error.clone(),
                        _ => BridgeError::InvalidStateTransition,
                    };
                    settle_accounting_preparation(&mut prepared, original).await?;
                    if let Some(run) = candidate.as_deref_mut() {
                        run.substitutable_preparation = provider_preparation_failure;
                    }
                }
                if let Some(run) = candidate.as_deref_mut() {
                    let original = match &outcome {
                        Attempt::Transient { err, .. } => Some(err.clone()),
                        Attempt::Fatal { error, .. } => {
                            error.clone().or(Some(BridgeError::InvalidStateTransition))
                        }
                        Attempt::EmptyFinal { .. } => Some(BridgeError::EmptyFinal),
                        Attempt::Canceled { .. } => Some(BridgeError::SessionExpired),
                        Attempt::Ok { .. } => None,
                    };
                    if let Some(original) = original {
                        let mut failure = run.failure.take().unwrap_or_else(|| {
                            if run.observed.load(std::sync::atomic::Ordering::Acquire) {
                                original.clone().into()
                            } else {
                                AccountingFailureV1::before_prompt(original.clone())
                            }
                        });
                        // Ordinary cancellation picks cancel_error.or(cleanup_error).
                        // Preserve that projection without dropping a dominant store failure.
                        if failure.persistence.is_none() {
                            failure.original = original;
                        }
                        let cleanup = {
                            let state = cleanup_tracker
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            state
                                .nodes
                                .get(&node.id)
                                .filter(|state| state.observed > cleanup_mark)
                                .and_then(|state| state.last_result.clone())
                                .unwrap_or(Ok(BackendCleanupDispositionV1::Complete))
                        };
                        // Keep an independent refusal veto before cleanup errors become Unknown.
                        run.cleanup_refused = cleanup.is_err();
                        failure = failure.with_checked_cleanup(cleanup);
                        if run.effects.has_effects() {
                            failure.replay.effects =
                                bridge_core::routing::ExclusionEvidenceV1::Present;
                        }
                        if cancel.is_cancelled() {
                            failure.preparation_exit =
                                bridge_core::translator::AccountingPreparationExitV1::Canceled;
                        }
                        if run.progress.visits.len() > candidate_visit_mark {
                            self.publish_candidate_failure(run, &mut failure, cancel)
                                .await;
                        }
                        if failure.persistence.is_some()
                            || run.restored_accounting_failure(&failure)
                        {
                            return Err(failure);
                        }
                        if run.observed.load(std::sync::atomic::Ordering::Acquire) {
                            run.preceding = Some(failure.clone());
                            run.harvest = Some(attempt_harvest.clone());
                        } else if let Some(preceding) = &run.preceding {
                            if (!matches!(&outcome, Attempt::Transient { .. })
                                || !should_retry_after_attempt)
                                && run.may_retain_preceding(&failure, cancel)
                            {
                                run.preparation_substituted = true;
                                failure.original = preceding.original.clone();
                                failure.persistence =
                                    failure.persistence.or(preceding.persistence.clone());
                                failure.replay = Default::default();
                                if let Some(harvest) = &run.harvest {
                                    let origin = attempt_harvest.origin;
                                    attempt_harvest = harvest.clone();
                                    if cancel.is_cancelled() {
                                        attempt_harvest.origin = origin;
                                    }
                                }
                            }
                        }
                        run.failure = Some(failure);
                    }
                }
                match outcome {
                    Attempt::Canceled { marker, usage } => {
                        if let (Some(obs_ctx), Some(start)) = (obs_ctx_opt.as_ref(), turn_started) {
                            ctx.observer.record(&ObsEvent::TurnFinished {
                                ctx: obs_ctx,
                                latency: start.elapsed(),
                                ttft: None,
                                outcome: &TurnOutcome::Canceled,
                            });
                            ctx.observer.record(&ObsEvent::UsageFinalized {
                                ctx: obs_ctx,
                                usage: usage.as_ref(),
                                fin: UsageFinalization::TurnFinal,
                            });
                        }
                        break 'node_loop (
                            marker,
                            false,
                            usage,
                            TurnOutcome::Canceled,
                            attempt_harvest.clone(),
                            None,
                        );
                    }
                    Attempt::Ok { text, usage } => {
                        if let (Some(obs_ctx), Some(start)) = (obs_ctx_opt.as_ref(), turn_started) {
                            ctx.observer.record(&ObsEvent::TurnFinished {
                                ctx: obs_ctx,
                                latency: start.elapsed(),
                                ttft: ttft_val,
                                outcome: &TurnOutcome::Success,
                            });
                            ctx.observer.record(&ObsEvent::UsageFinalized {
                                ctx: obs_ctx,
                                usage: usage.as_ref(),
                                fin: UsageFinalization::TurnFinal,
                            });
                        }
                        break 'node_loop (
                            text,
                            true,
                            usage,
                            TurnOutcome::Success,
                            attempt_harvest.clone(),
                            None,
                        );
                    }
                    Attempt::Fatal {
                        text,
                        usage,
                        failure_class,
                        error,
                    } => {
                        let fail_out = TurnOutcome::Failed(failure_class);
                        if let (Some(obs_ctx), Some(start)) = (obs_ctx_opt.as_ref(), turn_started) {
                            ctx.observer.record(&ObsEvent::TurnFinished {
                                ctx: obs_ctx,
                                latency: start.elapsed(),
                                ttft: ttft_val,
                                outcome: &fail_out,
                            });
                            ctx.observer.record(&ObsEvent::UsageFinalized {
                                ctx: obs_ctx,
                                usage: usage.as_ref(),
                                fin: UsageFinalization::TurnFinal,
                            });
                        }
                        break 'node_loop (
                            text,
                            false,
                            usage,
                            fail_out,
                            attempt_harvest.clone(),
                            error,
                        );
                    }
                    Attempt::EmptyFinal { usage } => {
                        let fail_out =
                            TurnOutcome::Failed(classify_failure(&BridgeError::EmptyFinal));
                        if let (Some(obs_ctx), Some(start)) = (obs_ctx_opt.as_ref(), turn_started) {
                            ctx.observer.record(&ObsEvent::TurnFinished {
                                ctx: obs_ctx,
                                latency: start.elapsed(),
                                ttft: ttft_val,
                                outcome: &fail_out,
                            });
                            ctx.observer.record(&ObsEvent::UsageFinalized {
                                ctx: obs_ctx,
                                usage: usage.as_ref(),
                                fin: UsageFinalization::TurnFinal,
                            });
                        }
                        break 'node_loop (
                            format!(
                                "[node {} failed: {:?}]",
                                node.id.as_str(),
                                BridgeError::EmptyFinal
                            ),
                            false,
                            usage,
                            fail_out,
                            attempt_harvest.clone(),
                            Some(BridgeError::EmptyFinal),
                        );
                    }
                    Attempt::Transient {
                        err,
                        usage,
                        cleanup_allows_retry,
                        invalidation,
                    } => {
                        let err_for_log = err.clone();
                        let fail_class = classify_failure(&err);
                        let fail_out = TurnOutcome::Failed(fail_class);
                        if let (Some(obs_ctx), Some(start)) = (obs_ctx_opt.as_ref(), turn_started) {
                            ctx.observer.record(&ObsEvent::TurnFinished {
                                ctx: obs_ctx,
                                latency: start.elapsed(),
                                ttft: None,
                                outcome: &fail_out,
                            });
                            ctx.observer.record(&ObsEvent::UsageFinalized {
                                ctx: obs_ctx,
                                usage: usage.as_ref(),
                                fin: UsageFinalization::TurnFinal,
                            });
                        }
                        if should_retry_after_attempt && cleanup_allows_retry {
                            invalidation.apply(self.registry.as_ref()).await;
                            tracing::warn!(
                                node = node.id.as_str(),
                                attempt,
                                error = ?err_for_log,
                                "node retry"
                            );
                            let retry = node.retry.as_ref().expect("retry attempts require policy");
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    let harvest = if let Some(harvest) = candidate.as_ref().and_then(|run| run.harvest.as_ref()) {
                                        let mut harvest = harvest.clone();
                                        harvest.origin = CompletionBodyOrigin::BridgeSyntheticCancellation;
                                        harvest
                                    } else { node_harvest_meta(wf_id, node, run_id, ctx, attempt,
                                        PrefixAttestationCapability::default(), PrefixAttestationStatus::default(),
                                        CompletionBodyOrigin::BridgeSyntheticCancellation)? };
                                    break 'node_loop (
                                        format!("[node {} canceled]", node.id.as_str()),
                                        false,
                                        None,
                                        TurnOutcome::Canceled,
                                        harvest,
                                        None,
                                    );
                                }
                                _ = tokio::time::sleep(retry.backoff_for(attempt)) => {}
                            }
                            attempt = attempt.saturating_add(1);
                            if let Some(run) = candidate.as_deref_mut() {
                                run.retry = true;
                            }
                            continue;
                        }
                        if should_retry_after_attempt {
                            break 'node_loop (
                                format!(
                                    "[node {} failed on attempt {attempt}: {err:?}]",
                                    node.id.as_str()
                                ),
                                false,
                                usage,
                                fail_out,
                                attempt_harvest.clone(),
                                Some(err),
                            );
                        }
                        break 'node_loop (
                            format!(
                                "[node {} failed after {attempts} attempts: {err:?}]",
                                node.id.as_str()
                            ),
                            false,
                            usage,
                            fail_out,
                            attempt_harvest.clone(),
                            Some(err),
                        );
                    }
                }
            }
        };

        if let Some(run) = candidate.as_deref_mut() {
            if !final_ok
                && !run.observed.load(std::sync::atomic::Ordering::Acquire)
                && run.preceding.is_some()
                && (!run.restored || run.preparation_substituted)
            {
                if !cancel.is_cancelled() {
                    if let Some(failure) = &run.failure {
                        final_primary_error = Some(failure.original.clone());
                        final_text =
                            format!("[node {} failed: {:?}]", node.id.as_str(), failure.original);
                    }
                }
                if let Some(harvest) = &run.harvest {
                    let origin = final_harvest.origin;
                    final_harvest = harvest.clone();
                    if cancel.is_cancelled() {
                        final_harvest.origin = origin;
                    }
                }
            }
        }
        let candidate_completion =
            candidate
                .as_ref()
                .filter(|_| final_ok)
                .map(|run| CandidateCompletionV1 {
                    store: run.store.clone(),
                    task: run.task.clone(),
                    node: run.node.clone(),
                    expected: run.progress.clone(),
                });
        // Emit NodeFinished exactly once after the retry loop.
        if candidate.is_none() {
            ctx.observer.record(&ObsEvent::NodeFinished {
                ctx: &node_obs_ctx,
                outcome: &final_node_outcome,
            });
        }
        let disposition = if candidate.as_ref().is_some_and(|run| run.restored)
            && cancel.is_cancelled()
            && !final_ok
        {
            NodeDisposition::Canceled
        } else {
            NodeDisposition::from_turn(&final_node_outcome)
        };
        Ok(NodeRunOutput {
            text: final_text,
            ok: final_ok,
            usage: final_usage,
            disposition,
            primary_error: final_primary_error,
            harvest: final_harvest,
            candidate_completion,
        })
    }

    /// Run a workflow from scratch (no prior checkpoints).
    /// Thin wrapper over [`run_from`](Self::run_from) with an empty seed and default context.
    pub fn run(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
    ) -> WorkflowStream {
        self.run_with_context(graph, input, run_id, cancel, WorkflowRunContext::default())
    }

    /// Run a workflow from scratch with an explicit per-request context.
    /// Thin wrapper over [`run_from_with_context`](Self::run_from_with_context) with an empty seed.
    pub fn run_with_context(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        ctx: WorkflowRunContext,
    ) -> WorkflowStream {
        self.run_with_diagnostic_context(
            graph,
            input,
            run_id,
            cancel,
            WorkflowDiagnosticContext::in_memory(ctx),
        )
    }

    pub fn run_with_diagnostic_context(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        ctx: WorkflowDiagnosticContext,
    ) -> WorkflowStream {
        self.run_from_with_diagnostic_context(graph, input, run_id, cancel, HashMap::new(), ctx)
    }

    pub fn run_with_context_and_dispatcher(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        ctx: WorkflowRunContext,
        dispatcher: Arc<dyn WorkflowNodeDispatcher>,
    ) -> WorkflowStream {
        self.run_with_diagnostic_context_and_dispatcher(
            graph,
            input,
            run_id,
            cancel,
            WorkflowDiagnosticContext::in_memory(ctx),
            dispatcher,
        )
    }

    pub fn run_with_diagnostic_context_and_dispatcher(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        ctx: WorkflowDiagnosticContext,
        dispatcher: Arc<dyn WorkflowNodeDispatcher>,
    ) -> WorkflowStream {
        self.run_from_with_diagnostic_context_and_dispatcher(
            graph,
            input,
            run_id,
            cancel,
            HashMap::new(),
            ctx,
            dispatcher,
        )
    }

    /// Resume a workflow from a pre-loaded seed of already-completed node outputs.
    /// Seeded nodes are treated as done; only un-seeded nodes actually run.
    /// `run()` is a thin wrapper over this with an empty seed and default context.
    ///
    /// Each seed entry is `(output_text, ok, usage)`, matching the `NodeFinished` payload.
    ///
    /// # Errors (streamed)
    /// - `BridgeError::ConfigInvalid` if a seed key is not in `graph.nodes`.
    /// - `BridgeError::ConfigInvalid` if the seed is not closed under `inputs`
    ///   (a non-root seeded node's upstream is missing from the seed).
    pub fn run_from(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: HashMap<String, (String, bool, Option<UsageSnapshot>)>,
    ) -> WorkflowStream {
        self.run_from_with_context(
            graph,
            input,
            run_id,
            cancel,
            seed,
            WorkflowRunContext::default(),
        )
    }

    /// Resume a workflow from a pre-loaded seed with an explicit per-request context.
    /// The context is forwarded opaquely to each node's `configure_session` call
    /// (via `SessionSpec.cwd`). The scheduling/topo logic does NOT read it.
    pub fn run_from_with_context(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: HashMap<String, (String, bool, Option<UsageSnapshot>)>,
        ctx: WorkflowRunContext,
    ) -> WorkflowStream {
        self.run_from_with_diagnostic_context(
            graph,
            input,
            run_id,
            cancel,
            seed,
            WorkflowDiagnosticContext::in_memory(ctx),
        )
    }

    pub fn run_from_with_diagnostic_context(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: HashMap<String, (String, bool, Option<UsageSnapshot>)>,
        ctx: WorkflowDiagnosticContext,
    ) -> WorkflowStream {
        let (
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            policy_trigger,
            frozen_authority,
            accounting,
        ) = ctx.into_parts();
        self.run_from_with_context_inner(
            graph,
            input,
            run_id,
            cancel,
            seed,
            None,
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            policy_trigger,
            frozen_authority,
            accounting,
            None,
        )
    }

    pub fn run_from_v2_with_diagnostic_context(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: StructuredWorkflowSeedV1,
        ctx: WorkflowDiagnosticContext,
    ) -> WorkflowStream {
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
        let (
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            policy_trigger,
            frozen_authority,
            accounting,
        ) = ctx.into_parts();
        self.run_from_with_context_inner(
            graph,
            input,
            run_id,
            cancel,
            legacy_seed,
            Some(seed),
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            policy_trigger,
            frozen_authority,
            accounting,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_from_with_context_and_dispatcher(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: HashMap<String, (String, bool, Option<UsageSnapshot>)>,
        ctx: WorkflowRunContext,
        dispatcher: Arc<dyn WorkflowNodeDispatcher>,
    ) -> WorkflowStream {
        self.run_from_with_diagnostic_context_and_dispatcher(
            graph,
            input,
            run_id,
            cancel,
            seed,
            WorkflowDiagnosticContext::in_memory(ctx),
            dispatcher,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_from_with_diagnostic_context_and_dispatcher(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: HashMap<String, (String, bool, Option<UsageSnapshot>)>,
        ctx: WorkflowDiagnosticContext,
        dispatcher: Arc<dyn WorkflowNodeDispatcher>,
    ) -> WorkflowStream {
        let (
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            policy_trigger,
            frozen_authority,
            accounting,
        ) = ctx.into_parts();
        self.run_from_with_context_inner(
            graph,
            input,
            run_id,
            cancel,
            seed,
            None,
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            policy_trigger,
            frozen_authority,
            accounting,
            Some(dispatcher),
        )
    }

    /// Forward composite failures to a detached owner without projecting them.
    #[allow(clippy::too_many_arguments)]
    pub fn run_from_with_accounting_failures(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: HashMap<String, (String, bool, Option<UsageSnapshot>)>,
        structured_seed: Option<StructuredWorkflowSeedV1>,
        ctx: WorkflowDiagnosticContext,
    ) -> WorkflowAccountingStreamV1 {
        let (
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            policy_trigger,
            frozen_authority,
            accounting,
        ) = ctx.into_parts();
        self.run_from_with_context_accounting_inner(
            graph,
            input,
            run_id,
            cancel,
            seed,
            structured_seed,
            ctx,
            diagnostic_factory,
            prompt_dispatch,
            policy_trigger,
            frozen_authority,
            accounting,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_from_with_context_inner(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: HashMap<String, (String, bool, Option<UsageSnapshot>)>,
        structured_seed: Option<StructuredWorkflowSeedV1>,
        ctx: WorkflowRunContext,
        diagnostic_factory: Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: Option<PromptDispatchBarrier>,
        policy_trigger_barrier: Option<PolicyTriggerBarrier>,
        frozen_authority: Option<FrozenWorkflowAuthority>,
        accounting: Option<WorkflowAccountingInvocationV1>,
        dispatcher: Option<Arc<dyn WorkflowNodeDispatcher>>,
    ) -> WorkflowStream {
        Box::pin(
            self.run_from_with_context_accounting_inner(
                graph,
                input,
                run_id,
                cancel,
                seed,
                structured_seed,
                ctx,
                diagnostic_factory,
                prompt_dispatch,
                policy_trigger_barrier,
                frozen_authority,
                accounting,
                dispatcher,
            )
            .map(|item| item.map_err(|failure| failure.surfaced_error())),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_from_with_context_accounting_inner(
        &self,
        graph: Arc<WorkflowGraph>,
        input: String,
        run_id: String,
        cancel: CancellationToken,
        seed: HashMap<String, (String, bool, Option<UsageSnapshot>)>,
        structured_seed: Option<StructuredWorkflowSeedV1>,
        ctx: WorkflowRunContext,
        diagnostic_factory: Arc<dyn DiagnosticObserverFactory>,
        prompt_dispatch: Option<PromptDispatchBarrier>,
        policy_trigger_barrier: Option<PolicyTriggerBarrier>,
        frozen_authority: Option<FrozenWorkflowAuthority>,
        accounting: Option<WorkflowAccountingInvocationV1>,
        dispatcher: Option<Arc<dyn WorkflowNodeDispatcher>>,
    ) -> WorkflowAccountingStreamV1 {
        let this = WorkflowExecutor {
            registry: self.registry.clone(),
            accounting,
            local_fallback: self.local_fallback.clone(),
            #[cfg(test)]
            preflight_metadata_fault: std::sync::atomic::AtomicBool::new(false),
        };
        Box::pin(async_stream::stream! {
            if this.local_fallback.as_ref().is_some_and(|local| {
                if let Some(restored) = &local.restored {
                    this.accounting.is_none() || frozen_authority.is_none()
                        || restored.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                            .keys().any(|node| seed.contains_key(node.as_str()))
                        || restored.completed.iter().any(|(node, output)| {
                            seed.get(node.as_str()).is_none_or(|(text, ok, usage)|
                                text != &output.output || *ok != output.ok || usage != &output.usage)
                        })
                } else {
                    !seed.is_empty() || structured_seed.is_some()
                }
            }) {
                yield Err(BridgeError::InvalidStateTransition.into());
                return;
            }
            if let Some(authority) = frozen_authority.as_ref() {
                if graph.as_ref() != &authority.run_spec.graph {
                    yield Err(BridgeError::ConfigMismatch { field: "workflow_graph" }.into());
                    return;
                }
            }
            match (&frozen_authority, &structured_seed) {
                (Some(_), None) if !seed.is_empty() => {
                    yield Err(BridgeError::ConfigInvalid {
                        reason: "V2 resume requires structured node terminal evidence".into(),
                    }.into());
                    return;
                }
                (None, Some(_)) => {
                    yield Err(BridgeError::ConfigInvalid {
                        reason: "structured node terminal evidence requires a frozen V2 run".into(),
                    }.into());
                    return;
                }
                _ => {}
            }
            if let Some(structured) = structured_seed.as_ref() {
                if structured.nodes.len() != seed.len()
                    || structured
                        .nodes
                        .keys()
                        .any(|node| !seed.contains_key(node.as_str()))
                {
                    yield Err(BridgeError::ConfigInvalid {
                        reason: "V2 resume checkpoint and terminal sets differ".into(),
                    }.into());
                    return;
                }
                for checkpoint in structured.nodes.values() {
                    if checkpoint.terminal.encode_canonical().is_err()
                        || checkpoint.ok != terminal_completed_v1(&checkpoint.terminal)
                    {
                        yield Err(BridgeError::ConfigInvalid {
                            reason: "V2 resume checkpoint terminal is invalid".into(),
                        }.into());
                        return;
                    }
                }
            }
            let cleanup_clock = ctx
                .make_rich_sink
                .as_ref()
                .and_then(|factory| factory.monotonic_clock())
                .unwrap_or_else(|| {
                    Arc::new(bridge_core::attempt_activity::SystemMonotonicClock::start())
                });
            let cleanup_tracker = Arc::new(WorkflowCleanupTracker::new(cleanup_clock.clone()));
            let mut budget_failure: Option<AccountingFailureV1> = None;
            // Off-mode audit exemption (§18-7, operator-adjudicated): audit
            // rows are durable whenever the feature is enabled for at least
            // one node that can still RUN in this invocation; workflows with
            // zero runnable enabled nodes are audit-exempt. Seeded nodes are
            // already-completed resume outputs — they are never re-sanitized
            // (§15.2 criterion 17) and therefore need no audit durability, so
            // a fully-seeded resume passes even with a non-retaining store.
            let audit_required = graph.nodes.iter().any(|node| {
                matches!(
                    node.harvest_sanitization.unwrap_or_default(),
                    HarvestSanitizationMode::AttestedPrefixV1
                ) && !seed.contains_key(node.id.as_str())
            });
            if audit_required && !ctx.harvest_audit_store.retains_audit_records() {
                if let Some(node) = graph.nodes.iter().find(|node| {
                    matches!(
                        node.harvest_sanitization.unwrap_or_default(),
                        HarvestSanitizationMode::AttestedPrefixV1
                    ) && !seed.contains_key(node.id.as_str())
                }) {
                    yield Err(BridgeError::ConfigInvalid {
                        reason: format!(
                            "workflow node {} enables harvest_sanitization=attested_prefix_v1 but this workflow context has no retaining harvest audit store",
                            node.id.as_str()
                        ),
                    }.into());
                    return;
                }
            }
            let base_render_vars = match render_vars_for_input(&input) {
                Ok(vars) => vars,
                Err(msg) => {
                    yield Ok(WorkflowEvent::CleanupObserved {
                        disposition: WorkflowCleanupDisposition::NotNeeded,
                        duration_ms: 0,
                    });
                    yield Ok(WorkflowEvent::Terminal {
                        outcome: WorkflowOutcome::Failed,
                        output: msg,
                    });
                    return;
                }
            };

            // --- Seed validation ---
            // 1. Every seed key must name a real node.
            let node_ids: HashSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
            for key in seed.keys() {
                if !node_ids.contains(key.as_str()) {
                    yield Err(BridgeError::ConfigInvalid {
                        reason: "resume seed references unknown node".into(),
                    }.into());
                    return;
                }
            }
            // 2. The seed must be closed under inputs: for every seeded non-root node,
            //    all of its declared inputs must also be in the seed.
            for node in graph.nodes.iter() {
                if seed.contains_key(node.id.as_str()) {
                    for inp in &node.inputs {
                        if !seed.contains_key(inp.as_str()) {
                            yield Err(BridgeError::ConfigInvalid {
                                reason: "resume seed is not closed under inputs".into(),
                            }.into());
                            return;
                        }
                    }
                }
            }

            let mut dispositions: HashMap<String, NodeDisposition> = match structured_seed.as_ref() {
                Some(structured) => structured
                    .nodes
                    .iter()
                    .map(|(node, checkpoint)| {
                        (
                            node.as_str().to_owned(),
                            disposition_from_terminal_v1(&checkpoint.terminal),
                        )
                    })
                    .collect(),
                None => seed
                    .iter()
                    .map(|(node, (_, ok, _))| {
                        (
                            node.clone(),
                            if *ok {
                                NodeDisposition::Completed
                            } else {
                                NodeDisposition::Failed
                            },
                        )
                    })
                    .collect(),
            };
            let mut outputs: HashMap<String, (String, bool, Option<UsageSnapshot>)> = seed;
            let mut done: HashSet<String> = outputs.keys().cloned().collect();
            let terminal_id = graph.terminal().map(|n| n.id.as_str().to_string()).unwrap_or_default();

            // Box the per-node future to one uniform type: the `schedule_ready!`
            // macro expands at two textual sites and each bare `async move {}`
            // would otherwise be a *distinct* anonymous type, which a monomorphic
            // `FuturesUnordered<Fut>` cannot hold.
            let mut inflight: FuturesUnordered<NodeFut> = FuturesUnordered::new();
            let preflight_cache: PreflightCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
            let mut scheduled: HashSet<String> = HashSet::new();
            let mut stop_scheduling = false; // drain in-flight, schedule nothing new
            let mut node_cancels = BTreeMap::<NodeId, CancellationToken>::new();
            let mut post_transfer_terminalizers = BTreeMap::<NodeId, CancellationToken>::new();
            use NodePrimaryDispositionV1::{CanceledPolicy, CanceledWorkflow};
            let mut cancellation_primaries = BTreeMap::<NodeId, NodePrimaryDispositionV1>::new();
            let mut root_cancellation_primary = cancel.is_cancelled().then_some(CanceledWorkflow);
            macro_rules! observe_external_root_cancellation {
                () => {{
                    observe_external_root_cancellation!(cancel.is_cancelled());
                }};
                ($cancel_seen:expr) => {{
                    if $cancel_seen && root_cancellation_primary.is_none() {
                        root_cancellation_primary = Some(CanceledWorkflow);
                        for running in node_cancels.keys() {
                            cancellation_primaries
                                .entry(running.clone())
                                .or_insert(CanceledWorkflow);
                        }
                    }
                }};
            }
            macro_rules! record_cancellation_primary {
                ($node:expr, $primary:expr) => {{
                    let primary = $primary;
                    if primary == CanceledWorkflow {
                        root_cancellation_primary.get_or_insert(primary);
                    }
                    cancellation_primaries.entry($node.clone()).or_insert(primary);
                }};
            }
            let mut node_terminals = structured_seed
                .as_ref()
                .map(|structured| {
                    structured
                        .nodes
                        .iter()
                        .map(|(node, checkpoint)| (node.clone(), checkpoint.terminal.clone()))
                        .collect::<BTreeMap<_, _>>()
                })
                .unwrap_or_default();
            let mut node_refs = BTreeMap::<NodeId, PolicyNodeRefV1>::new();
            let mut scheduled_degraded_ancestry = BTreeMap::<NodeId, bool>::new();
            let mut scheduled_dependency_sets =
                BTreeMap::<NodeId, DependencySetRefV1>::new();
            let mut fanout_controller = frozen_authority
                .as_ref()
                .map(|authority| FanOutControllerV1::new(authority.run_spec.controls.fan_out.clone()));
            if let Some(authority) = frozen_authority.as_ref() {
                for node in &graph.nodes {
                    let identity = match authority.node_identity(node) {
                        Ok(identity) => identity,
                        Err(error) => {
                            yield Err(error.into());
                            return;
                        }
                    };
                    node_refs.insert(node.id.clone(), identity.node.clone());
                }
            }
            if let (Some(authority), Some(structured), Some(controller)) = (
                frozen_authority.as_ref(),
                structured_seed.as_ref(),
                fanout_controller.as_mut(),
            ) {
                match structured.policy_trigger.clone() {
                    Some(trigger) => {
                        if controller
                            .restore_committed_trigger(
                                &authority.run_spec.attempt_id,
                                trigger,
                                &node_terminals,
                                &node_refs,
                            )
                            .is_err()
                        {
                            yield Err(BridgeError::InvalidStateTransition.into());
                            return;
                        }
                    }
                    None => {
                        let has_trigger_reference = node_terminals
                            .values()
                            .any(|terminal| terminal.policy_trigger_id.is_some());
                        let qualifying_failure = node_terminals.values().any(|terminal| {
                            matches!(
                                terminal.primary,
                                NodePrimaryDispositionV1::Failed
                                    | NodePrimaryDispositionV1::TimedOut
                            )
                        });
                        if has_trigger_reference
                            || (qualifying_failure
                                && !node_terminals.values().any(bridge_core::governance::is_budget_stop_terminal_v1)
                                && !matches!(
                                    authority.run_spec.controls.fan_out,
                                    bridge_core::execution_policy::FanOutPolicyV1::BoundedIndependent
                                ))
                        {
                            yield Err(BridgeError::InvalidStateTransition.into());
                            return;
                        }
                    }
                }
                stop_scheduling = controller.admission_stopped();
            }

            // Push every not-done/not-scheduled node whose inputs are all done.
            // Returns the node ids newly scheduled (so the caller can emit NodeStarted).
            // NOTE: `ctx` is captured by clone into each node future (forwarded opaquely,
            // like `run_id`/`cancel`). The topo/scheduling logic above does NOT read it —
            // executor purity is preserved.
            macro_rules! schedule_ready {
                () => {{
                    let mut started: Vec<NodeId> = Vec::new();
                    if !stop_scheduling {
                        for n in graph.nodes.iter() {
                            let id = n.id.as_str();
                            if done.contains(id) || scheduled.contains(id) {
                                continue;
                            }
                            if n.inputs.iter().all(|i| done.contains(i.as_str())) {
                                scheduled.insert(id.to_string());
                                let mut owned: Vec<(String, String)> = base_render_vars.clone();
                                let synthesis_mode = frozen_authority
                                    .as_ref()
                                    .map(|authority| authority.run_spec.controls.synthesis);
                                let prepared_inputs = (|| {
                                    let mut rendered = BTreeMap::<NodeId, String>::new();
                                    let mut degraded_ancestry = false;
                                    let mut noncompleted_refs = Vec::<PolicyNodeRefV1>::new();
                                    for inp in &n.inputs {
                                        let (legacy_text, _, _) = outputs
                                            .get(inp.as_str())
                                            .ok_or(BridgeError::InvalidStateTransition)?;
                                        let rendered_text = match synthesis_mode {
                                            None => legacy_text.clone(),
                                            Some(SynthesisModeV1::Strict) => {
                                                let terminal = node_terminals
                                                    .get(inp)
                                                    .ok_or(BridgeError::InvalidStateTransition)?;
                                                if !terminal_completed_v1(terminal) {
                                                    noncompleted_refs.push(
                                                        node_refs
                                                            .get(inp)
                                                            .cloned()
                                                            .ok_or(BridgeError::InvalidStateTransition)?,
                                                    );
                                                }
                                                legacy_text.clone()
                                            }
                                            Some(SynthesisModeV1::Degraded) => {
                                                let terminal = node_terminals
                                                    .get(inp)
                                                    .ok_or(BridgeError::InvalidStateTransition)?;
                                                let (text, input_degraded) =
                                                    degraded_input_text_v1(legacy_text, Some(terminal))?;
                                                degraded_ancestry |= input_degraded;
                                                text
                                            }
                                        };
                                        rendered.insert(inp.clone(), rendered_text);
                                    }
                                    Ok::<_, BridgeError>((
                                        rendered,
                                        degraded_ancestry,
                                        noncompleted_refs,
                                    ))
                                })();
                                let (rendered_inputs, degraded_ancestry, noncompleted_refs) =
                                    match prepared_inputs {
                                        Ok(prepared) => prepared,
                                        Err(error) => {
                                            let node_id = n.id.clone();
                                            inflight.push(Box::pin(futures::future::ready((
                                                node_id,
                                                cleanup_clock.elapsed_ms(),
                                                Err(error.into()),
                                            ))) as NodeFut);
                                            continue;
                                        }
                                    };

                                if !noncompleted_refs.is_empty() {
                                    let dependency_set = match DependencySetRefV1::from_node_refs(
                                        noncompleted_refs,
                                    ) {
                                        Ok(dependency_set) => dependency_set,
                                        Err(_) => {
                                            let node_id = n.id.clone();
                                            inflight.push(Box::pin(futures::future::ready((
                                                node_id,
                                                cleanup_clock.elapsed_ms(),
                                                Err(BridgeError::InvalidStateTransition.into()),
                                            ))) as NodeFut);
                                            continue;
                                        }
                                    };
                                    scheduled_dependency_sets.insert(n.id.clone(), dependency_set);
                                    let output = node_run_output(
                                        graph.id.as_str(),
                                        n,
                                        &run_id,
                                        &ctx,
                                        format!(
                                            "[node {} skipped: dependency failure]",
                                            n.id.as_str()
                                        ),
                                        false,
                                        None,
                                        NodeDisposition::SkippedDependency,
                                        CompletionBodyOrigin::BridgeSyntheticStreamError,
                                    );
                                    inflight.push(Box::pin(futures::future::ready((
                                        n.id.clone(),
                                        cleanup_clock.elapsed_ms(),
                                        output.map_err(Into::into),
                                    ))) as NodeFut);
                                    continue;
                                }

                                scheduled_degraded_ancestry
                                    .insert(n.id.clone(), degraded_ancestry);
                                for inp in &n.inputs {
                                    if let Some(text) = rendered_inputs.get(inp) {
                                        owned.push((inp.as_str().into(), text.clone()));
                                    }
                                }
                                // Single-upstream alias: a node with exactly one input can render its
                                // predecessor's output as `{{draft}}` without hard-coding the predecessor's
                                // node id — so one refine prompt serves model-diverse legs whose draft nodes
                                // have distinct ids (e.g. reviewer_codex_draft / reviewer_claude_draft).
                                if let [only] = n.inputs.as_slice() {
                                    if let Some(text) = rendered_inputs.get(only) {
                                        owned.push(("draft".into(), text.clone()));
                                    }
                                }
                                if !n.inputs.is_empty() {
                                    let cost_rows: Vec<(String, Option<UsageSnapshot>)> = n.inputs.iter()
                                        .map(|inp| {
                                            (
                                                inp.as_str().to_string(),
                                                outputs
                                                    .get(inp.as_str())
                                                    .and_then(|(_, _, usage)| usage.clone()),
                                            )
                                        })
                                        .collect();
                                    owned.push(("workflow.costs".into(), render_costs_table(&cost_rows)));
                                    owned.push(("workflow.weights".into(), render_weights(&graph.panel)));
                                }
                                started.push(n.id.clone());
                                let node = n.clone();
                                let run_id = run_id.clone();
                                let node_cancel = cancel.child_token();
                                node_cancels.insert(n.id.clone(), node_cancel.clone());
                                let terminalizer = CancellationToken::new();
                                post_transfer_terminalizers
                                    .insert(n.id.clone(), terminalizer.clone());
                                let cancel = node_cancel;
                                let wf_id = graph.id.as_str().to_string();
                                let ctx = ctx.clone();
                                let diagnostic_factory = diagnostic_factory.clone();
                                let prompt_dispatch = prompt_dispatch.clone();
                                let cleanup_tracker = cleanup_tracker.clone();
                                let dispatcher = dispatcher.clone();
                                let preflight_cache = preflight_cache.clone();
                                let frozen_authority = frozen_authority.clone();
                                let scheduler_clock = cleanup_clock.clone();
                                let this = &this;
                                inflight.push(Box::pin(async move {
                                    let vars: HashMap<&str, &str> =
                                        owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                                    let output = tokio::select! {
                                        biased;
                                        output = this.run_node(
                                            &wf_id, &node, &vars, &run_id, &cancel, &ctx,
                                            &diagnostic_factory, &prompt_dispatch,
                                            cleanup_tracker.as_ref(), dispatcher.as_ref(),
                                            &preflight_cache, frozen_authority.as_ref(),
                                        ) => output,
                                        _ = terminalizer.cancelled() => node_run_output(
                                            &wf_id, &node, &run_id, &ctx,
                                            format!("[node {} canceled after cleanup transfer]", node.id.as_str()),
                                            false, None, NodeDisposition::Canceled,
                                            CompletionBodyOrigin::BridgeSyntheticCancellation,
                                        ).map_err(Into::into),
                                    };
                                    (
                                        node.id.clone(),
                                        scheduler_clock.elapsed_ms(),
                                        output,
                                    )
                                }) as NodeFut);
                            }
                        }
                    }
                    started
                }};
            }

            let scheduler_started_ms = cleanup_clock.elapsed_ms();
            for node in schedule_ready!() {
                let selection = graph.nodes.iter().find(|n| n.id == node)
                    .and_then(|n| this.configured_node_selection(n, frozen_authority.as_ref()));
                yield Ok(WorkflowEvent::NodeStarted { node, selection });
            }
            use crate::scheduler_arbitration::SchedulerArmV1 as Arm;
            let scheduler_active = ep::scheduler_activation_readiness_v1()
                == ep::SchedulerActivationReadinessV1::Armed
                && frozen_authority.as_ref().is_some_and(|authority| {
                    authority.run_spec.controls.deadline_activation
                        == ep::DeadlineActivationV2::AutomaticR2f1b
                });
            #[cfg(test)]
            let scheduler_active = scheduler_active
                || matches!(
                    ctx.post_recording_exit_fault,
                    Some(PostRecordingExitFaultForTest::SchedulerArmed(_))
                        | Some(PostRecordingExitFaultForTest::AcknowledgementExternalCancel(true))
                );
            let scheduler_schedule = AttemptScheduleV1::new(cleanup_clock.clone());
            let scheduler_work_cutoff_ms = frozen_authority
                .as_ref()
                .map(|authority| authority.run_spec.controls.effective_work_cutoff_ms())
                .unwrap_or(u64::MAX);
            let mut durable_trigger_acknowledgement = None;
            let mut durable_trigger_barrier: Option<BarrierFut> = None;
            let mut barrier_selected_evidence: Option<(NodeId, ReadyEventEvidenceValueV1)> =
                None;
            let mut retained_completed = Vec::new();
            let mut retained_event_evidence = ReadyEventEvidenceV1::new();
            let mut observed_arms = HashSet::new();
            let mut fixed_grace_timer = FixedGraceTimerV1::new();
            let mut fixed_grace_due_ms = None;
            let mut no_progress_epoch = NoProgressWarningEpochV1::new(0);
            let mut next_warning_due_ms = NO_PROGRESS_WARNING_INTERVAL_MS;
            let mut scheduler_cleanup: Option<(u64, u64)> = None;
            let mut retained_cleanup_transfers = Vec::new();
            macro_rules! arm_scheduler_cleanup {
                () => {
                    if scheduler_cleanup.is_none() {
                        let anchor = cleanup_clock.elapsed_ms();
                        let deadline = ep::cleanup_deadline_after_cancellation_ms_v1(
                            anchor.saturating_sub(scheduler_started_ms),
                            scheduler_work_cutoff_ms,
                        );
                        scheduler_cleanup = Some((anchor, deadline));
                    }
                };
            }
            // This macro is deliberately inside the stream, at every post-recording return site.
            // `async_stream` resumes only when the consumer polls; yielding the terminal error
            // before draining in-flight siblings and settling checkouts would allow a consumer
            // drop to skip sibling `forget_session` / legacy worktree cleanup or strand custody.
            // Validation-phase exits above the scheduler remain effect-free by construction.
            macro_rules! settle_error_before_yield {
                ($primary_error:expr) => {{
                    settle_error_before_yield!(
                        @inner $primary_error,
                        false,
                        HashSet::<NodeId>::new(),
                        false
                    );
                }};
                ($primary_error:expr, transfer_settled: $transferred:expr, had_untransferred: $untransferred:expr) => {{
                    settle_error_before_yield!(
                        @inner $primary_error,
                        true,
                        $transferred,
                        $untransferred
                    );
                }};
                (@inner $primary_error:expr, $deadline_already_fired:expr, $initial_transferred:expr, $initial_untransferred:expr) => {{
                    let primary_error = AccountingFailureV1::from($primary_error);
                    if !inflight.is_empty() {
                        for token in node_cancels.values() {
                            token.cancel();
                        }
                        let mut cleanup_deadline_fired = $deadline_already_fired;
                        let mut transferred_nodes: HashSet<NodeId> = $initial_transferred;
                        let mut had_untransferred = $initial_untransferred;
                        // Bound error drains even when the frozen R2f1b scheduler is not
                        // active (e.g. a legacy worktree sibling stalled in Git teardown)
                        // using the same `CLEANUP_TAIL_MS` budget and custody handoff path.
                        if !cleanup_deadline_fired {
                            arm_scheduler_cleanup!();
                        }
                        while !inflight.is_empty() {
                            let next_done = if cleanup_deadline_fired {
                                if !transferred_nodes.is_empty() || !had_untransferred {
                                    Some(inflight.next().await)
                                } else {
                                    match inflight.next().now_or_never() {
                                        Some(item) => Some(item),
                                        None => {
                                            tracing::warn!(
                                                remaining_nodes = ?node_cancels.keys().map(|n| n.as_str()).collect::<Vec<_>>(),
                                                "stopping workflow error drain after cleanup deadline with untransferred sibling(s)"
                                            );
                                            break;
                                        }
                                    }
                                }
                            } else if let Some((anchor, deadline)) = scheduler_cleanup {
                                let due_ms = anchor
                                    .saturating_add(deadline)
                                    .saturating_sub(scheduler_started_ms);
                                tokio::select! {
                                    biased;
                                    item = inflight.next() => Some(item),
                                    _ = wait_for_attempt_offset_v1(
                                        &scheduler_schedule,
                                        scheduler_started_ms,
                                        due_ms,
                                    ) => {
                                        cleanup_deadline_fired = true;
                                        let _ = scheduler_cleanup.take();
                                        let (confirmed, untransferred, _secondary_error) =
                                            transfer_cleanup_deadline_for_nodes(
                                                cleanup_tracker.as_ref(),
                                                cleanup_clock.as_ref(),
                                                &scheduler_schedule,
                                                scheduler_started_ms,
                                                &node_cancels,
                                                &post_transfer_terminalizers,
                                                &mut retained_cleanup_transfers,
                                                anchor,
                                                deadline,
                                                true,
                                            )
                                            .await;
                                        transferred_nodes = confirmed;
                                        had_untransferred = untransferred;
                                        None
                                    }
                                }
                            } else {
                                Some(inflight.next().await)
                            };
                            if let Some(Some((drained_node_id, _ready_at_ms, drained_output))) =
                                next_done
                            {
                                node_cancels.remove(&drained_node_id);
                                post_transfer_terminalizers.remove(&drained_node_id);
                                transferred_nodes.remove(&drained_node_id);
                                match drained_output {
                                    Err(error)
                                        if matches!(
                                            error.original,
                                            BridgeError::BudgetRefused { .. }
                                        ) =>
                                    {
                                        budget_failure.get_or_insert(error);
                                    }
                                    Ok(output) => {
                                        if let Some(
                                            error @ BridgeError::BudgetRefused { .. },
                                        ) = &output.primary_error
                                        {
                                            budget_failure
                                                .get_or_insert_with(|| error.clone().into());
                                        }
                                    }
                                    Err(error) => {
                                        tracing::warn!(
                                            node = drained_node_id.as_str(),
                                            error = ?error.original,
                                            "discarding secondary sibling error during workflow error drain"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    settle_materialized_workflow_checkouts_bounded(
                        cleanup_tracker.as_ref(),
                        terminal_error_checkout_outcome(cancel.is_cancelled()),
                        &scheduler_schedule,
                        scheduler_started_ms,
                        POST_DEADLINE_CUSTODY_BOUND_MS,
                    )
                    .await;
                    // Keep the refusal observable even when a later error aborts the drain.
                    if let Some(failure) = budget_failure.take() {
                        yield Err(failure);
                    }
                    yield Err(primary_error);
                    return;
                }};
            }
            loop {
                observe_external_root_cancellation!();
                if node_cancels.is_empty() {
                    scheduler_cleanup = None;
                    fixed_grace_due_ms = None;
                }

                if inflight.is_empty()
                    && durable_trigger_barrier.is_none()
                    && durable_trigger_acknowledgement.is_none()
                    && retained_completed.is_empty()
                {
                    break;
                }
                let workflow_cancel_observable_before_wait = cancel.is_cancelled();
                // Budget refusal explains the absent terminal; it must not mint an
                // impossibility cancellation. Deadlines and cleanup polling stay live.
                let mut impossibility_proof = (scheduler_active && budget_failure.is_none())
                    .then(|| scheduler_impossibility_proof_v1(
                        graph.as_ref(), &done, &node_cancels, stop_scheduling,
                    ))
                    .flatten()
                    .filter(|_| !observed_arms.contains(&Arm::MechanicallyProvedImpossibility));
                let cleanup_due_ms = scheduler_cleanup
                    .map(|(anchor, deadline)| anchor.saturating_add(deadline))
                    .map(|due| due.saturating_sub(scheduler_started_ms))
                    .unwrap_or(u64::MAX);
                let wait_due_ms = fixed_grace_due_ms
                    .unwrap_or(u64::MAX)
                    .min(if !observed_arms.contains(&Arm::AbsoluteCutoff) {
                        scheduler_work_cutoff_ms
                    } else {
                        u64::MAX
                    })
                    .min(next_warning_due_ms)
                    .min(cleanup_due_ms);
                let barrier_armed = durable_trigger_barrier.is_some();
                let scheduler_wake = scheduler_select_v1!(
                    &mut inflight,
                    scheduler_active,
                    &mut durable_trigger_barrier,
                    barrier_armed,
                    durable_trigger_acknowledgement.is_some(),
                    cancel,
                    observed_arms.contains(&Arm::WorkflowOrExternalCancellation),
                    &scheduler_schedule,
                    scheduler_started_ms,
                    fixed_grace_due_ms,
                    (!observed_arms.contains(&Arm::AbsoluteCutoff))
                        .then_some(scheduler_work_cutoff_ms),
                    impossibility_proof.is_some(),
                    next_warning_due_ms,
                    wait_due_ms
                );
                let mut selected_arm = scheduler_wake.arm();
                let mut ready = match scheduler_wake {
                    SchedulerWakeV1::NodeCompletion(Some(first)) => {
                        observe_external_root_cancellation!();
                        let mut ready = vec![first];
                        while let Some(Some(next)) = inflight.next().now_or_never() {
                            ready.push(next);
                        }
                        ready
                    }
                    SchedulerWakeV1::BarrierAcknowledgement(acknowledgement) => {
                        durable_trigger_barrier = None;
                        durable_trigger_acknowledgement = Some(acknowledgement);
                        Vec::new()
                    }
                    SchedulerWakeV1::NodeCompletion(None) | SchedulerWakeV1::Control(_) => Vec::new(),
                };
                let mut post_cutoff_nodes = HashSet::new();
                if !ready.is_empty() && durable_trigger_acknowledgement.is_none() {
                    if let Some(barrier) = durable_trigger_barrier.as_mut() {
                        if let Some(acknowledgement) = barrier.as_mut().now_or_never() {
                            durable_trigger_barrier = None;
                            durable_trigger_acknowledgement = Some(acknowledgement);
                        }
                    }
                }
                #[cfg(test)]
                if !ready.is_empty()
                    && ctx.post_recording_exit_fault
                        == Some(PostRecordingExitFaultForTest::SchedulerArmed(true))
                {
                    durable_trigger_barrier = None;
                    durable_trigger_acknowledgement =
                        Some(PolicyTriggerBarrierResultV1::ServedPrimaryCommitted);
                }
                if scheduler_active && selected_arm == Arm::DrainReadyNodeCompletions {
                    let arbitration = arbitrate_ready_batch_v1(
                        ready,
                        sa::SchedulerArbitrationReadinessV1 {
                            ready_node_completions: Vec::new(),
                            durable_trigger_barrier_acknowledgements:
                                durable_trigger_acknowledgement.is_some(),
                            workflow_or_external_cancellation: cancel.is_cancelled()
                                && !observed_arms
                                    .contains(&Arm::WorkflowOrExternalCancellation),
                            fixed_grace_expired: fixed_grace_due_ms.is_some_and(|bound| {
                                scheduler_schedule.observe(scheduler_started_ms, bound).due
                            }),
                            absolute_cutoff_reached: !observed_arms.contains(&Arm::AbsoluteCutoff)
                                && scheduler_schedule
                                    .observe(scheduler_started_ms, scheduler_work_cutoff_ms)
                                    .due,
                            mechanical_impossibility_proved: impossibility_proof.is_some(),
                            no_progress_snapshot_due: scheduler_schedule
                                .observe(scheduler_started_ms, next_warning_due_ms)
                                .due,
                        },
                        sa::SchedulerTieFactsV1 {
                            absolute_cutoff_at_ms:
                                scheduler_started_ms.saturating_add(scheduler_work_cutoff_ms),
                            inflight_nodes: node_cancels.keys().cloned().collect(),
                        },
                    );
                    if arbitration.cutoff_applied {
                        arm_scheduler_cleanup!();
                    }
                    for node in &arbitration.nodes_to_cancel {
                        if let Some(token) = node_cancels.get(node) {
                            record_cancellation_primary!(node, CanceledPolicy);
                            token.cancel();
                        }
                    }
                    if arbitration.cutoff_applied {
                        observed_arms.insert(Arm::AbsoluteCutoff);
                        stop_scheduling = true;
                    }
                    selected_arm = arbitration.winner;
                    post_cutoff_nodes = arbitration.post_cutoff_nodes;
                    ready = arbitration.ready;
                } else {
                    ready.sort_by(|left, right| left.0.cmp(&right.0));
                }

                match selected_arm {
                    Arm::DrainReadyNodeCompletions => {}
                    Arm::DurableTriggerBarrierAcknowledgements => {
                        let barrier = durable_trigger_acknowledgement
                            .take()
                            .expect("the acknowledgement arm is state-gated");
                        if let Some((node, mut evidence)) =
                            barrier_selected_evidence.take()
                        {
                            evidence.2 = Some(barrier.clone());
                            retained_event_evidence.insert(node, evidence);
                        }
                        #[cfg(test)]
                        inject_acknowledgement_external_cancel_for_test(&ctx, &cancel);
                        let acknowledgement_cancelled = cancel.is_cancelled();
                        observe_external_root_cancellation!(acknowledgement_cancelled);
                        let action = fanout_controller.as_mut().map_or(
                            PolicyActionV1::None,
                            |controller| {
                                controller.acknowledge_barrier(barrier, acknowledgement_cancelled)
                            },
                        );
                        match action {
                            PolicyActionV1::CancelRunningSiblings => {
                                arm_scheduler_cleanup!();
                                for (node, token) in &node_cancels {
                                    record_cancellation_primary!(node, CanceledPolicy);
                                    token.cancel();
                                }
                            }
                            PolicyActionV1::GlobalCancelAndDrain => {
                                arm_scheduler_cleanup!();
                                for node in node_cancels.keys() {
                                    record_cancellation_primary!(node, CanceledPolicy);
                                }
                                root_cancellation_primary.get_or_insert(CanceledPolicy);
                                cancel.cancel();
                            }
                            PolicyActionV1::ArmManualGrace { grace_ms } => {
                                let now = scheduler_schedule
                                    .observe(scheduler_started_ms, u64::MAX)
                                    .elapsed_ms;
                                let Some(trigger) = fanout_controller
                                    .as_ref()
                                    .and_then(FanOutControllerV1::trigger)
                                else {
                                    settle_error_before_yield!(
                                        BridgeError::InvalidStateTransition
                                    );
                                };
                                if fixed_grace_timer
                                    .arm(
                                        trigger.node.clone(),
                                        trigger.id.clone(),
                                        grace_ms,
                                        now,
                                        scheduler_work_cutoff_ms,
                                    )
                                    .is_err()
                                {
                                    settle_error_before_yield!(
                                        BridgeError::InvalidStateTransition
                                    );
                                }
                                fixed_grace_due_ms = Some(now.saturating_add(grace_ms));
                            }
                            PolicyActionV1::None => {}
                        }
                    }
                    Arm::WorkflowOrExternalCancellation
                    | Arm::AbsoluteCutoff
                    | Arm::MechanicallyProvedImpossibility => {
                        observed_arms.insert(selected_arm);
                        if selected_arm == Arm::MechanicallyProvedImpossibility {
                            let _proof = impossibility_proof
                                .take()
                                .expect("the impossibility arm requires a minted proof");
                        }
                        stop_scheduling = true;
                        arm_scheduler_cleanup!();
                        let primary = if selected_arm == Arm::WorkflowOrExternalCancellation {
                            CanceledWorkflow
                        } else {
                            CanceledPolicy
                        };
                        for (node, token) in &node_cancels {
                            record_cancellation_primary!(node, primary);
                            token.cancel();
                        }
                    }
                    Arm::FixedGraceExpiry => {
                        fixed_grace_due_ms = None;
                        let now = scheduler_schedule
                            .observe(scheduler_started_ms, u64::MAX)
                            .elapsed_ms;
                        if fixed_grace_timer.observe_elapsed(now).is_err()
                            || fanout_controller
                                .as_mut()
                                .map_or(
                                    PolicyActionV1::None,
                                    FanOutControllerV1::expire_manual_grace,
                                )
                                != PolicyActionV1::CancelRunningSiblings
                        {
                            settle_error_before_yield!(BridgeError::InvalidStateTransition);
                        }
                        arm_scheduler_cleanup!();
                        for (node, token) in &node_cancels {
                            record_cancellation_primary!(node, CanceledPolicy);
                            token.cancel();
                        }
                    }
                    Arm::DueNoProgressSnapshots => {
                        let warning = no_progress_epoch
                            .poll_elapsed(
                                scheduler_schedule
                                    .observe(scheduler_started_ms, next_warning_due_ms)
                                    .elapsed_ms,
                            )
                            .warning()
                            .expect("a reached warning boundary has a due ordinal");
                        tracing::warn!(
                            ordinal = warning.ordinal,
                            superseded = warning.superseded_ordinal_count,
                            "workflow attempt has made no meaningful progress"
                        );
                        next_warning_due_ms = warning
                            .ordinal
                            .saturating_add(1)
                            .saturating_mul(NO_PROGRESS_WARNING_INTERVAL_MS)
                            .saturating_add(warning.last_meaningful_progress_elapsed_ms);
                    }
                    Arm::WaitForNodeActivityControlOrClock => {
                        if let Some((anchor, deadline)) = scheduler_cleanup.take() {
                            let (transferred_nodes, had_untransferred, transfer_error) =
                                transfer_cleanup_deadline_for_nodes(
                                    cleanup_tracker.as_ref(),
                                    cleanup_clock.as_ref(),
                                    &scheduler_schedule,
                                    scheduler_started_ms,
                                    &node_cancels,
                                    &post_transfer_terminalizers,
                                    &mut retained_cleanup_transfers,
                                    anchor,
                                    deadline,
                                    false,
                                )
                                .await;
                            if let Some(error) = transfer_error {
                                settle_error_before_yield!(
                                    error,
                                    transfer_settled: transferred_nodes,
                                    had_untransferred: had_untransferred
                                );
                            }
                        }
                        observe_external_root_cancellation!();
                    }
                }
                if ready.is_empty() && retained_completed.is_empty() {
                    continue;
                }

                // Pre-scan the ready batch before any fallible completion processing
                // (`node_run_output`, `commit_harvested_completion`, policy finalize, etc.)
                // so already-popped nodes are detached from `node_cancels` /
                // `post_transfer_terminalizers` and any `BudgetRefused` in the batch is
                // preserved even if an earlier sibling triggers `settle_error_before_yield!`.
                for (node_id, _ready_at_ms, raw_output) in &ready {
                    node_cancels.remove(node_id);
                    post_transfer_terminalizers.remove(node_id);
                    match raw_output {
                        Err(error) if matches!(error.original, BridgeError::BudgetRefused { .. }) => {
                            budget_failure.get_or_insert_with(|| error.clone());
                        }
                        Ok(output) => {
                            if let Some(error @ BridgeError::BudgetRefused { .. }) =
                                &output.primary_error
                            {
                                budget_failure.get_or_insert_with(|| error.clone().into());
                            }
                        }
                        Err(_) => {}
                    }
                }
                let mut completed = Vec::with_capacity(ready.len());
                let mut ready_terminals = Vec::with_capacity(ready.len());
                let mut ready_event_evidence = ReadyEventEvidenceV1::new();
                for (node_id, _ready_at_ms, raw_output) in ready {
                    let raw_output = match raw_output {
                        Ok(output) => output,
                        Err(error) if matches!(error.original, BridgeError::BudgetRefused { .. }) => {
                            let node = graph.nodes.iter().find(|node| node.id == node_id)
                                .expect("a completion belongs to the workflow");
                            let mut output = match node_run_output(
                                graph.id.as_str(), node, &run_id, &ctx,
                                format!("[node {} failed: {}]", node_id.as_str(), error.original.client_message()),
                                false, None, NodeDisposition::Failed,
                                CompletionBodyOrigin::BridgeSyntheticStreamError,
                            ) {
                                Ok(output) => output,
                                Err(error) => { settle_error_before_yield!(error); }
                            };
                            output.primary_error = Some(error.original.clone());
                            budget_failure.get_or_insert(error);
                            output
                        }
                        Err(error) => {
                            settle_error_before_yield!(error);
                        }
                    };
                    if let Some(error @ BridgeError::BudgetRefused { .. }) = &raw_output.primary_error {
                        budget_failure.get_or_insert_with(|| error.clone().into());
                    }
                    stop_scheduling |= budget_failure.is_some();
                    let NodeRunOutput {
                        text: raw_text,
                        ok,
                        usage,
                        disposition,
                        primary_error,
                        harvest,
                        candidate_completion,
                    } = raw_output;
                    let degraded_ancestry = scheduled_degraded_ancestry
                        .remove(&node_id)
                        .unwrap_or(false);
                    let dependency_set = scheduled_dependency_sets.remove(&node_id);
                    let post_cutoff = post_cutoff_nodes.remove(&node_id);
                    let disposition = if post_cutoff {
                        NodeDisposition::Canceled
                    } else {
                        disposition
                    };
                    let ok = ok && !post_cutoff;
                    let disposition = if disposition == NodeDisposition::Completed
                        && degraded_ancestry
                    {
                        NodeDisposition::CompletedDegraded
                    } else {
                        disposition
                    };
                    // §18-7 Off-mode audit exemption: with zero runnable enabled
                    // nodes there is no audit commit at all — Off mode is the §7.1
                    // identity, so the raw body IS the effective body, and no
                    // KeptOff decision is minted only to be discarded by a noop
                    // store. When any runnable node enables the feature, EVERY
                    // completion of the run (enabled and Off nodes alike, §18-4
                    // regardless of `ok`) commits its bundle before release.
                    let text = if audit_required {
                        let committed = match commit_harvested_completion(
                            &harvest.context,
                            harvest.mode,
                            &harvest.capability,
                            &harvest.producer_id,
                            harvest.origin,
                            raw_text,
                            harvest.status.clone(),
                            ctx.harvest_audit_store.as_ref(),
                        )
                        .await
                        {
                            Ok(committed) => committed,
                            Err(error) => {
                                settle_error_before_yield!(BridgeError::from(error));
                            }
                        };
                        if let Some(factory) = &ctx.make_rich_sink {
                            let sink = factory.make(&node_id);
                            sink.record(bridge_core::orch::OrchEventKind::HarvestSanitizationDecision {
                                audit_id: committed.audit_id.clone(),
                                run_id: harvest.context.session_id.as_str().to_string(),
                                node_id: node_id.as_str().to_string(),
                                attempt_id: harvest.context.attempt,
                                producer_id: harvest.producer_id.clone(),
                                mode: committed.decision.mode,
                                decision: committed.decision.decision,
                                reason: committed.decision.reason.clone(),
                            });
                            if let Err(error) = sink.flush().await {
                                tracing::warn!(
                                    node = node_id.as_str(),
                                    audit_id = committed.audit_id.as_str(),
                                    error = ?error,
                                    "harvest sanitization decision event flush failed"
                                );
                            }
                        }
                        committed.effective_body
                    } else {
                        raw_text
                    };
                    let (cleanup, cleanup_error) = cleanup_tracker.node_observation(&node_id);
                    let terminal_error = primary_error.as_ref().or(cleanup_error.as_ref());
                    if disposition == NodeDisposition::Canceled {
                        observe_external_root_cancellation!();
                    }
                    let primary = match disposition {
                        NodeDisposition::Completed | NodeDisposition::CompletedDegraded => {
                            NodePrimaryDispositionV1::Completed
                        }
                        NodeDisposition::Failed
                            if terminal_error.is_some_and(is_timeout_error) =>
                        {
                            NodePrimaryDispositionV1::TimedOut
                        }
                        NodeDisposition::Failed => NodePrimaryDispositionV1::Failed,
                        NodeDisposition::Canceled => cancellation_primaries
                            .get(&node_id)
                            .copied()
                            .unwrap_or(if root_cancellation_primary == Some(CanceledWorkflow) {
                                CanceledWorkflow
                            } else {
                                NodePrimaryDispositionV1::CanceledNode
                            }),
                        NodeDisposition::SkippedDependency => {
                            NodePrimaryDispositionV1::SkippedDependency
                        }
                        NodeDisposition::NotStartedPolicy => {
                            NodePrimaryDispositionV1::NotStartedPolicy
                        }
                    };
                    ready_terminals.push(ReadyNodeTerminalV1 {
                        node: node_id.clone(),
                        terminal: NodeTerminalV1 {
                            schema_version: EXECUTION_POLICY_SCHEMA_V1,
                            primary,
                            cleanup,
                            cause: dependency_set
                                .map(NodeCauseV1::skipped_dependency)
                                .or_else(|| terminal_error.map(NodeCauseV1::from_bridge_error)),
                            prompt_may_have_been_accepted:
                                prompt_acceptance_for_terminal(primary_error.as_ref()),
                            degraded_ancestry,
                            policy_trigger_id: None,
                        },
                    });
                    completed.push((node_id, text, ok, usage, disposition, candidate_completion));
                }

                let mut action = PolicyActionV1::None;
                if ready_terminals.is_empty() {
                } else if let (Some(controller), Some(authority)) =
                    (fanout_controller.as_mut().filter(|_| budget_failure.is_none()), frozen_authority.as_ref())
                {
                    #[cfg(test)]
                    if ctx.post_recording_exit_fault
                        == Some(PostRecordingExitFaultForTest::PolicyFinalize)
                    {
                        settle_error_before_yield!(BridgeError::InvalidStateTransition);
                    }

                    let selection = match controller.finalize_ready_batch(
                        &authority.run_spec.attempt_id,
                        ready_terminals,
                        &node_refs,
                        workflow_cancel_observable_before_wait,
                    ) {
                        Ok(selection) => selection,
                        Err(_) => {
                            settle_error_before_yield!(BridgeError::InvalidStateTransition);
                        }
                    };
                    let trigger_json = match selection.trigger.as_ref() {
                        Some(trigger) => match canonical_trigger_json_v1(trigger) {
                            Ok(encoded) => Some(encoded),
                            Err(error) => {
                                settle_error_before_yield!(error);
                            }
                        },
                        None => None,
                    };
                    let mut selected_node = None;
                    #[cfg(test)]
                    if ctx.post_recording_exit_fault == Some(PostRecordingExitFaultForTest::Encode)
                    {
                        settle_error_before_yield!(BridgeError::InvalidStateTransition);
                    }

                    for ready in &selection.terminals {
                        let terminal_json = match canonical_terminal_json_v1(&ready.terminal) {
                            Ok(encoded) => encoded,
                            Err(error) => {
                                settle_error_before_yield!(error);
                            }
                        };
                        let selected = selection.trigger.as_ref().is_some_and(|trigger| {
                            ready.terminal.policy_trigger_id.as_ref() == Some(&trigger.id)
                        });
                        if selected {
                            selected_node = Some(ready.node.clone());
                        }
                        ready_event_evidence.insert(
                            ready.node.clone(),
                            (
                                terminal_json,
                                selected.then(|| trigger_json.clone()).flatten(),
                                None,
                            ),
                        );
                    }
                    if let (Some(trigger_json), Some(selected_node)) =
                        (trigger_json, selected_node)
                    {
                        let Some((_, output, ok, usage, _, _)) = completed
                            .iter()
                            .find(|(node, ..)| node == &selected_node)
                        else {
                            settle_error_before_yield!(BridgeError::InvalidStateTransition);
                        };
                        let Some((terminal_json, _, _)) =
                            ready_event_evidence.get(&selected_node)
                        else {
                            settle_error_before_yield!(BridgeError::InvalidStateTransition);
                        };
                        let checkpoint = PolicyTriggerCheckpointV1 {
                            node: selected_node.clone(),
                            output: output.clone(),
                            ok: *ok,
                            usage: usage.clone(),
                            terminal_json: terminal_json.clone(),
                            policy_trigger_json: trigger_json,
                        };
                        if scheduler_active {
                            if durable_trigger_barrier.is_some() {
                                settle_error_before_yield!(BridgeError::InvalidStateTransition);
                            }
                            let admission = authority.run_spec.ledger_admission.clone();
                            let barrier = policy_trigger_barrier.clone();
                            durable_trigger_barrier = Some(Box::pin(async move {
                                reach_policy_trigger_barrier_v1(
                                    &admission,
                                    barrier.as_ref(),
                                    checkpoint,
                                )
                                .await
                            }));
                            let evidence = ready_event_evidence
                                .remove(&selected_node)
                                .expect("the selected completion has evidence");
                            barrier_selected_evidence = Some((selected_node, evidence));
                        } else {
                            let barrier = reach_policy_trigger_barrier_v1(
                                &authority.run_spec.ledger_admission,
                                policy_trigger_barrier.as_ref(),
                                checkpoint,
                            )
                            .await;
                            #[cfg(test)]
                            inject_acknowledgement_external_cancel_for_test(&ctx, &cancel);
                            let acknowledgement_cancelled = cancel.is_cancelled();
                            observe_external_root_cancellation!(acknowledgement_cancelled);
                            ready_event_evidence
                                .get_mut(&selected_node)
                                .expect("the selected completion has evidence")
                                .2 = Some(barrier.clone());
                            action = controller
                                .acknowledge_barrier(barrier, acknowledgement_cancelled);
                        }
                    }
                    for ready in selection.terminals {
                        node_terminals.insert(ready.node, ready.terminal);
                    }
                    stop_scheduling |= controller.admission_stopped();
                } else {
                    for ready in ready_terminals {
                        if frozen_authority.is_some() {
                            let encoded = match canonical_terminal_json_v1(&ready.terminal) {
                                Ok(encoded) => encoded,
                                Err(error) => { settle_error_before_yield!(error); }
                            };
                            ready_event_evidence.insert(ready.node.clone(), (encoded, None, None));
                        }
                        node_terminals.insert(ready.node, ready.terminal);
                    }
                }

                match action {
                    PolicyActionV1::CancelRunningSiblings => for (node, token) in &node_cancels {
                        record_cancellation_primary!(node, CanceledPolicy);
                        token.cancel();
                    },
                    PolicyActionV1::GlobalCancelAndDrain => {
                        for node in node_cancels.keys() {
                            record_cancellation_primary!(node, CanceledPolicy);
                        }
                        root_cancellation_primary.get_or_insert(CanceledPolicy);
                        cancel.cancel();
                    }
                    PolicyActionV1::None | PolicyActionV1::ArmManualGrace { .. } => {}
                }
                retained_completed.append(&mut completed);
                retained_event_evidence.append(&mut ready_event_evidence);
                if durable_trigger_barrier.is_some() {
                    continue;
                }
                let mut completed = std::mem::take(&mut retained_completed);
                completed.sort_by(|left, right| left.0.cmp(&right.0));
                let mut ready_event_evidence = std::mem::take(&mut retained_event_evidence);
                let scheduler_elapsed_ms = scheduler_schedule
                    .observe(scheduler_started_ms, u64::MAX).elapsed_ms;

                if scheduler_active && !completed.is_empty() {
                    let elapsed_ms = scheduler_elapsed_ms;
                    no_progress_epoch.observe_activity(&AttemptActivity {
                        phase: AttemptPhase::Waiter,
                        reason: ActivityReason::CompletedSetGrowth,
                        kind: ActivityKind::MeaningfulProgress,
                        elapsed_ms,
                        advance: done.len().saturating_add(completed.len()) as u64,
                    });
                    next_warning_due_ms = no_progress_epoch
                        .last_meaningful_progress_elapsed_ms()
                        .saturating_add(NO_PROGRESS_WARNING_INTERVAL_MS);
                }
                for (node_id, text, ok, usage, disposition, candidate_completion) in completed {
                    let (terminal_json, policy_trigger_json, policy_trigger_barrier_result) =
                        ready_event_evidence
                            .remove(&node_id)
                            .map(|(terminal, trigger, barrier)| {
                                (Some(terminal), trigger, barrier)
                            })
                            .unwrap_or((None, None, None));
                    // NodeCompletion: commit the effective node result before emitting
                    // completion or exposing its output to downstream scheduling. Later
                    // run arbitration, errors and cancellation cannot revoke this node.
                    if let Some(completion) = candidate_completion.filter(|_| ok) {
                        // Project the scheduler's settled evidence verbatim. Direct
                        // candidate callers retain their evidence-free contract.
                        if terminal_json.is_none() || matches!(
                            policy_trigger_barrier_result,
                            Some(PolicyTriggerBarrierResultV1::PrimaryFailed)
                        ) {
                            settle_error_before_yield!(BridgeError::StoreFailure);
                        }
                        if let Err(error) = completion.publish(CandidateOutputV1 {
                            output: text.clone(), ok, usage: usage.clone(),
                        }, terminal_json.as_deref(), policy_trigger_json.as_deref()).await {
                            settle_error_before_yield!(error);
                        }
                    }
                    yield Ok(WorkflowEvent::NodeFinished {
                        node: node_id.clone(),
                        ok,
                        output: text.clone(),
                        usage: usage.clone(),
                        terminal_json,
                        policy_trigger_json,
                        policy_trigger_barrier_result,
                    });
                    done.insert(node_id.as_str().to_string());
                    dispositions.insert(node_id.as_str().to_string(), disposition);
                    outputs.insert(node_id.as_str().to_string(), (text, ok, usage));
                }
                observe_external_root_cancellation!();
                if cancel.is_cancelled() {
                    // Stop scheduling NEW nodes, but keep draining so every already-in-flight
                    // sibling completes its run_node cancel branch (backend.cancel() +
                    // forget_session()). Do NOT `break` — that drops in-flight futures
                    // mid-cleanup → stranded ACP sessions (dual-review blocker).
                    stop_scheduling = true;
                }
                for node in schedule_ready!() {
                    let selection = graph.nodes.iter().find(|n| n.id == node)
                    .and_then(|n| this.configured_node_selection(n, frozen_authority.as_ref()));
                yield Ok(WorkflowEvent::NodeStarted { node, selection });
                }
            }
            observe_external_root_cancellation!();
            if frozen_authority.is_some() || budget_failure.is_some() {
                let mut missing = graph
                    .nodes
                    .iter()
                    .filter(|node| !node_terminals.contains_key(&node.id))
                    .map(|node| node.id.clone())
                    .collect::<Vec<_>>();
                missing.sort();
                for node in missing {
                    let (primary, disposition, text) = if root_cancellation_primary == Some(CanceledWorkflow) {
                        (
                            CanceledWorkflow,
                            NodeDisposition::Canceled,
                            format!("[node {} canceled: workflow]", node.as_str()),
                        )
                    } else if budget_failure.is_some()
                        || observed_arms.contains(&Arm::AbsoluteCutoff)
                        || observed_arms.contains(&Arm::MechanicallyProvedImpossibility)
                        || fanout_controller.as_ref().is_some_and(|controller| {
                            controller.admission_stopped() && controller.trigger().is_some()
                        })
                    {
                        (
                            NodePrimaryDispositionV1::NotStartedPolicy,
                            NodeDisposition::NotStartedPolicy,
                            format!("[node {} not started: policy]", node.as_str()),
                        )
                    } else {
                        settle_error_before_yield!(BridgeError::InvalidStateTransition);
                    };
                    let terminal = NodeTerminalV1 {
                        schema_version: EXECUTION_POLICY_SCHEMA_V1,
                        primary,
                        cleanup: NodeCleanupV1 {
                            disposition: NodeCleanupDispositionV1::NotNeeded,
                            duration_ms: 0,
                        },
                        cause: None,
                        prompt_may_have_been_accepted: false,
                        degraded_ancestry: false,
                        policy_trigger_id: None,
                    };
                    let terminal_json = match canonical_terminal_json_v1(&terminal) {
                        Ok(terminal_json) => terminal_json,
                        Err(error) => {
                            settle_error_before_yield!(error);
                        }
                    };
                    node_terminals.insert(node.clone(), terminal);
                    done.insert(node.as_str().to_owned());
                    dispositions.insert(node.as_str().to_owned(), disposition);
                    outputs.insert(node.as_str().to_owned(), (text.clone(), false, None));
                    yield Ok(WorkflowEvent::NodeFinished {
                        node,
                        ok: false,
                        output: text,
                        usage: None,
                        terminal_json: Some(terminal_json),
                        policy_trigger_json: None,
                        policy_trigger_barrier_result: None,
                    });
                }
                #[cfg(test)]
                if ctx.post_recording_exit_fault == Some(PostRecordingExitFaultForTest::Invariant) {
                    settle_error_before_yield!(BridgeError::InvalidStateTransition);
                }

                if node_terminals.len() != graph.nodes.len() {
                    settle_error_before_yield!(BridgeError::InvalidStateTransition);
                }
            }
            let (term_text, _, _usage) = outputs.get(&terminal_id).cloned().unwrap_or_default();
            let outcome = if budget_failure.is_some() {
                WorkflowOutcome::Failed
            } else { dispositions
                .get(&terminal_id)
                .copied()
                .map(NodeDisposition::workflow_outcome)
                .unwrap_or_else(|| {
                    // Cancellation stops downstream scheduling. If an in-flight
                    // node reports a concrete failure (including failed cancel
                    // or teardown), that evidence outranks the generic canceled
                    // fallback for the never-started terminal node.
                    if dispositions.values().any(|d| {
                        matches!(
                            d,
                            NodeDisposition::Failed
                                | NodeDisposition::SkippedDependency
                                | NodeDisposition::NotStartedPolicy
                        )
                    }) {
                        WorkflowOutcome::Failed
                    } else if cancel.is_cancelled() {
                        WorkflowOutcome::Canceled
                    } else {
                        WorkflowOutcome::Failed
                    }
                }) };
            let (cleanup_disposition, cleanup_ms) = cleanup_tracker.observation();
            // ---- R2f1b §5.1 WORKFLOW-LEVEL CHECKOUT DISPOSITION (slice 2c2) ------------------
            // "After every node is terminal, an all-healthy global workflow outcome may mint
            // deletion capabilities and perform the existing normal success cleanup. Any failed,
            // degraded, canceled, timed-out, mechanically impossible, or cleanup-ambiguous global
            // outcome runs `preserve_after_cancel` for EVERY materialized checkout, including
            // nodes that completed earlier."
            //
            // This is the only place in the workspace that can produce
            // `WorkflowCheckoutOutcomeV1::GloballyHealthy`, and it runs strictly after the node
            // loop, so no node-local success can reach it. The health test is a CONJUNCTION and
            // every clause is a separate way to be unhealthy:
            //
            //  * the terminal node's own outcome is `Completed` — not `CompletedDegraded`, which
            //    §5.1 names as a preserving outcome in its own right;
            //  * EVERY node disposition is `Completed` — this is the clause that keeps a
            //    successful terminal node from deleting a failed sibling's checkout under
            //    `bounded_independent`, and it also covers skipped, not-started-by-policy, and
            //    timed-out nodes, none of which are healthy;
            //  * no node cleanup failed — §5.1's "cleanup-ambiguous" outcome;
            //  * the run was not cancelled, tested independently of the terminal disposition
            //    because a cancellation can land after the terminal node completed.
            //
            // Anything else preserves, and the reason is `Cancellation` only when the run really
            // was cancelled: a failure recorded as a cancellation would put the wrong trigger in a
            // durable R2f2 claim.
            let checkout_outcome = workflow_checkout_outcome(
                &outcome,
                cleanup_disposition,
                cancel.is_cancelled(),
                dispositions.values().copied(),
            );
            settle_materialized_workflow_checkouts(cleanup_tracker.as_ref(), checkout_outcome).await;
            yield Ok(WorkflowEvent::CleanupObserved {
                disposition: cleanup_disposition,
                duration_ms: cleanup_ms,
            });
            yield Ok(WorkflowEvent::Terminal { outcome, output: term_text });
            if let Some(failure) = budget_failure {
                yield Err(failure);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{RetryPolicy, WorkflowGraph, WorkflowNode};
    use bridge_core::diagnostics::{
        DiagnosticEvent, DiagnosticFailureClass, DiagnosticPhase, DiagnosticRedactor,
        FailureDiagnostic, FailureDiagnosticInput, FailureDisposition, PhaseStatus,
    };
    use bridge_core::domain::{Part, PermissionRequest, RegistrySnapshot, SessionSpec};
    use bridge_core::error::BridgeError;
    use bridge_core::ids::{AgentId, AttemptId, NodeId, SessionId, WorkflowId};
    use bridge_core::ports::{
        AgentBackend, AgentRegistry, BackendResourceFlightV1, BackendStream, BoundEntryUseV1,
        Lease, Resolved, Update,
    };
    use bridge_core::resource_flight::{BoundedRecoveryReasonV1, ResourceFlightIdV1};
    use bridge_core::retained_resource_flight::{
        InMemoryResourceFlightJournal, NoopResourceFlightResultPublisher, ResourceActionIntentV1,
        ResourceFlightKeyV1, ResourceFlightOwnerV1, ResourceFlightRegistryV1,
        RetainedResourceFlight, RetainedResourceFlightConfigV1,
    };
    use futures::StreamExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio_util::sync::CancellationToken;

    use crate::run_spec::WorkflowRunSpecV1;
    use bridge_core::execution_policy::{
        freeze_direct_checkout_v1, freeze_node_execution_identity_v1, freeze_provider_attempt_v1,
        resolve_execution_policy_v1, ExecutionPolicyInvocationV1, FrozenProviderLogicalSessionV1,
        HistoryAllocationKindV1, LedgerAdmissionV1, PolicyActivationV1, PolicyNodeRefV1,
        ProviderFreezeInputV1, WorkflowControlDefaultsV1,
    };

    #[test]
    fn cleanup_duration_is_the_union_of_overlapping_intervals() {
        let tracker = WorkflowCleanupTracker::default();
        let node = NodeId::parse("cleanup-node").unwrap();
        tracker.record_interval(&node, 0, 30, &Ok(BackendCleanupDispositionV1::Complete));
        tracker.record_interval(&node, 10, 40, &Err(BridgeError::StoreFailure));
        tracker.record_interval(&node, 60, 70, &Ok(BackendCleanupDispositionV1::Complete));

        assert_eq!(
            tracker.observation(),
            (WorkflowCleanupDisposition::Failed, 50)
        );
        assert_eq!(
            tracker.node_observation(&node).0,
            NodeCleanupV1 {
                disposition: NodeCleanupDispositionV1::Failed,
                duration_ms: 50,
            }
        );
    }

    #[test]
    fn cleanup_tracker_preserves_protective_backend_dispositions() {
        for (backend, workflow) in [
            (
                BackendCleanupDispositionV1::Retained,
                WorkflowCleanupDisposition::Retained,
            ),
            (
                BackendCleanupDispositionV1::Preserved,
                WorkflowCleanupDisposition::Preserved,
            ),
            (
                BackendCleanupDispositionV1::Unknown,
                WorkflowCleanupDisposition::Unknown,
            ),
        ] {
            let tracker = WorkflowCleanupTracker::default();
            let node = NodeId::parse("protective-cleanup-node").unwrap();
            tracker.record_interval(&node, 0, 0, &Ok(backend));

            assert_eq!(tracker.observation().0, workflow);
            assert_eq!(
                tracker.node_observation(&node).0.disposition,
                NodeCleanupDispositionV1::UnknownLegacy
            );
            assert_eq!(
                workflow_checkout_outcome(
                    &WorkflowOutcome::Completed,
                    workflow,
                    false,
                    [NodeDisposition::Completed].into_iter(),
                ),
                WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::NodeFailure)
            );
        }
    }

    /// R2f1b slice 2b1, R-11 "workflow cold cleanup": pins the PATH COLLAPSE the worktree
    /// backend's `observed_cleanup_refuses_to_delete_a_checkout_that_has_a_custody_record` relies
    /// on. `cleanup_cold_session` is this crate's entire node-end deletion pressure on a
    /// checkout, and it reaches the backend through exactly two methods —
    /// `forget_session_observed` and `release_session_observed`. Because both are `AgentBackend`
    /// trait methods, a `WorktreeBackend` inner routes them into `run_cleanup_flight`, where the
    /// single fail-closed gate lives.
    ///
    /// Discriminates a later edit that adds a direct `release_session` / `forget_session` /
    /// `retire` call here: those are recorded separately and must stay unused, so the collapse
    /// claim cannot silently rot into a bypass.
    #[tokio::test]
    async fn cold_cleanup_reaches_the_backend_only_through_the_observed_methods() {
        #[derive(Default)]
        struct Calls {
            seen: Mutex<Vec<&'static str>>,
        }
        struct RecordingBackend {
            calls: Arc<Calls>,
        }
        #[async_trait::async_trait]
        impl AgentBackend for RecordingBackend {
            async fn prompt(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                self.calls.seen.lock().unwrap().push("prompt");
                Ok(Box::pin(tokio_stream::iter(Vec::<
                    Result<Update, BridgeError>,
                >::new())))
            }
            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                self.calls.seen.lock().unwrap().push("cancel");
                Ok(())
            }
            async fn forget_session(&self, _s: &SessionId) {
                self.calls.seen.lock().unwrap().push("forget_session");
            }
            async fn release_session(&self, _s: &SessionId) {
                self.calls.seen.lock().unwrap().push("release_session");
            }
            async fn forget_session_observed(
                &self,
                _s: &SessionId,
                _o: Arc<dyn DiagnosticObserver>,
            ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
                self.calls.seen.lock().unwrap().push("forget_observed");
                Ok(bridge_core::ports::BackendCleanupDispositionV1::Retained)
            }
            async fn release_session_observed(
                &self,
                _s: &SessionId,
                _o: Arc<dyn DiagnosticObserver>,
            ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
                self.calls.seen.lock().unwrap().push("release_observed");
                Ok(bridge_core::ports::BackendCleanupDispositionV1::Unknown)
            }
            async fn retire(&self) -> Result<(), BridgeError> {
                self.calls.seen.lock().unwrap().push("retire");
                Ok(())
            }
        }

        let calls = Arc::new(Calls::default());
        let backend: Arc<dyn AgentBackend> = Arc::new(RecordingBackend {
            calls: calls.clone(),
        });
        let observer: Arc<dyn DiagnosticObserver> =
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default());
        let node = NodeId::parse("cold-cleanup-node").unwrap();
        let session = SessionId::parse("cold-cleanup-session").unwrap();
        let tracker = WorkflowCleanupTracker::default();

        for (action, expected) in [
            (
                ColdCleanupAction::Forget,
                BackendCleanupDispositionV1::Retained,
            ),
            (
                ColdCleanupAction::Release,
                BackendCleanupDispositionV1::Unknown,
            ),
        ] {
            assert_eq!(
                cleanup_cold_session(&node, &backend, &session, &observer, action, &tracker).await,
                Ok(expected)
            );
        }

        assert_eq!(
            calls.seen.lock().unwrap().as_slice(),
            ["forget_observed", "release_observed"],
            "cold cleanup must reach the backend only through the two observed methods"
        );
    }

    #[derive(Default)]
    pub(super) struct Rec {
        pub configured: Mutex<bool>,
        pub prompts: Mutex<Vec<String>>,
        pub prompt_parts: Mutex<Vec<Vec<Part>>>,
        pub prompt_sessions: Mutex<Vec<SessionId>>,
        pub cancels: Mutex<u32>,
        pub forgets: Mutex<u32>,
    }
    pub(super) struct FakeBackend {
        pub reply: String,
        pub rec: Arc<Rec>,
    }
    #[async_trait::async_trait]
    impl AgentBackend for FakeBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.rec
                .prompts
                .lock()
                .unwrap()
                .push(parts.iter().map(|p| p.text.clone()).collect());
            self.rec.prompt_parts.lock().unwrap().push(parts);
            self.rec.prompt_sessions.lock().unwrap().push(_s.clone());
            let updates = vec![
                Ok(Update::Text(self.reply.clone())),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ];
            Ok(Box::pin(tokio_stream::iter(updates)))
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            *self.rec.cancels.lock().unwrap() += 1;
            Ok(())
        }
        async fn forget_session(&self, _s: &SessionId) {
            *self.rec.forgets.lock().unwrap() += 1;
        }
        async fn configure_session(
            &self,
            _s: &SessionId,
            _spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            *self.rec.configured.lock().unwrap() = true;
            Ok(())
        }
    }
    pub(super) struct NoopLease;
    impl Lease for NoopLease {}
    pub(super) fn minimal_entry(id: &AgentId) -> bridge_core::domain::AgentEntry {
        bridge_core::domain::AgentEntry {
            id: id.clone(),
            cmd: Some("x".into()),
            base_url: None,
            api_key_env: None,
            args: vec![],
            kind: bridge_core::domain::AgentKind::Acp,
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
    pub(super) struct FakeRegistry {
        pub backends: std::collections::HashMap<String, (String, Arc<Rec>)>,
    }
    #[async_trait::async_trait]
    impl AgentRegistry for FakeRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            let (reply, rec) =
                self.backends
                    .get(id.as_str())
                    .cloned()
                    .ok_or(BridgeError::UnknownAgent {
                        id: id.as_str().into(),
                    })?;
            Ok(Resolved {
                entry: Arc::new(minimal_entry(id)),
                backend: Arc::new(FakeBackend { reply, rec }),
                lease: Box::new(NoopLease),
            })
        }
        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }
        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }
        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    #[derive(Default)]
    struct MarkerDiagnostic;

    #[async_trait::async_trait]
    impl DiagnosticObserver for MarkerDiagnostic {
        async fn record(&self, _event: DiagnosticEvent) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct CapturingDiagnostic {
        events: Mutex<Vec<DiagnosticEvent>>,
    }

    #[async_trait::async_trait]
    impl DiagnosticObserver for CapturingDiagnostic {
        async fn record(&self, event: DiagnosticEvent) -> Result<(), BridgeError> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }

    #[derive(Default)]
    struct CapturingDiagnosticFactory {
        observers: Mutex<Vec<Arc<CapturingDiagnostic>>>,
    }

    impl CapturingDiagnosticFactory {
        fn events(&self) -> Vec<DiagnosticEvent> {
            self.observers
                .lock()
                .unwrap()
                .iter()
                .flat_map(|observer| observer.events.lock().unwrap().clone())
                .collect()
        }
    }

    impl DiagnosticObserverFactory for CapturingDiagnosticFactory {
        fn make(&self, _node: &NodeId, _attempt: u32) -> Arc<dyn DiagnosticObserver> {
            let observer = Arc::new(CapturingDiagnostic::default());
            self.observers.lock().unwrap().push(observer.clone());
            observer
        }
    }

    type RecordedDiagnostic = (String, u32, Arc<dyn DiagnosticObserver>);

    #[derive(Default)]
    struct RecordingDiagnosticFactory {
        made: Mutex<Vec<RecordedDiagnostic>>,
    }

    impl DiagnosticObserverFactory for RecordingDiagnosticFactory {
        fn make(&self, node: &NodeId, attempt: u32) -> Arc<dyn DiagnosticObserver> {
            let observer: Arc<dyn DiagnosticObserver> = Arc::new(MarkerDiagnostic);
            self.made
                .lock()
                .unwrap()
                .push((node.as_str().to_string(), attempt, observer.clone()));
            observer
        }
    }

    #[derive(Default)]
    struct RecordingRichSink {
        events: AtomicUsize,
        flushes: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl bridge_core::ports::RichEventSink for RecordingRichSink {
        fn record(&self, _kind: bridge_core::orch::OrchEventKind) {
            self.events.fetch_add(1, Ordering::SeqCst);
        }

        async fn flush(&self) -> Result<(), BridgeError> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct RecordingRichFactory {
        sink: Arc<RecordingRichSink>,
    }

    impl RichEventSinkFactory for RecordingRichFactory {
        fn make(&self, _node: &NodeId) -> Arc<dyn bridge_core::ports::RichEventSink> {
            self.sink.clone()
        }
    }

    #[derive(Default)]
    struct FailingRichSink {
        flushes: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl bridge_core::ports::RichEventSink for FailingRichSink {
        fn record(&self, _kind: bridge_core::orch::OrchEventKind) {}

        async fn flush(&self) -> Result<(), BridgeError> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Err(BridgeError::StoreFailure)
        }
    }

    struct FailingRichFactory {
        sink: Arc<FailingRichSink>,
    }

    impl RichEventSinkFactory for FailingRichFactory {
        fn make(&self, _node: &NodeId) -> Arc<dyn bridge_core::ports::RichEventSink> {
            self.sink.clone()
        }
    }

    struct CompositePathBackend {
        prompts: Mutex<Vec<Arc<dyn DiagnosticObserver>>>,
        cleanups: Mutex<Vec<(&'static str, Arc<dyn DiagnosticObserver>)>>,
        calls: AtomicUsize,
        fail_first: bool,
        final_answer: bool,
        stream_failure: bool,
        cleanup_disposition: BackendCleanupDispositionV1,
    }

    impl CompositePathBackend {
        fn new(fail_first: bool) -> Self {
            Self {
                prompts: Mutex::new(Vec::new()),
                cleanups: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                fail_first,
                final_answer: true,
                stream_failure: false,
                cleanup_disposition: BackendCleanupDispositionV1::Complete,
            }
        }

        fn commentary_only(stream_failure: bool) -> Self {
            Self {
                prompts: Mutex::new(Vec::new()),
                cleanups: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                fail_first: false,
                final_answer: false,
                stream_failure,
                cleanup_disposition: BackendCleanupDispositionV1::Complete,
            }
        }

        fn with_cleanup_disposition(disposition: BackendCleanupDispositionV1) -> Self {
            Self {
                cleanup_disposition: disposition,
                ..Self::new(false)
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentBackend for CompositePathBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            panic!("workflow must use prompt_with_observers")
        }

        async fn prompt_with_observers(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
            observers: BackendObservers,
        ) -> Result<BackendStream, BridgeError> {
            self.prompts.lock().unwrap().push(observers.diagnostic);
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_first && call == 0 {
                return Err(BridgeError::AgentTimedOut);
            }
            if let Some(sink) = observers.rich {
                sink.record(bridge_core::orch::OrchEventKind::Plan { entries: vec![] });
            }
            let text = if self.final_answer {
                Update::FinalAnswer("OK".into())
            } else {
                Update::Text("OK".into())
            };
            let terminal = if self.stream_failure {
                Err(BridgeError::FrameError)
            } else {
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                })
            };
            Ok(Box::pin(tokio_stream::iter(vec![Ok(text), terminal])))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn configure_bound_session(
            &self,
            _session: &SessionId,
            _spec: &bridge_core::execution_policy::BoundSessionSpecV1,
        ) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn forget_session_observed(
            &self,
            _session: &SessionId,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.cleanups.lock().unwrap().push(("forget", observer));
            Ok(self.cleanup_disposition)
        }

        async fn release_session_observed(
            &self,
            _session: &SessionId,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.cleanups.lock().unwrap().push(("release", observer));
            Ok(self.cleanup_disposition)
        }
    }

    struct CompositePathRegistry {
        backend: Arc<CompositePathBackend>,
        resolutions: Mutex<Vec<Arc<dyn DiagnosticObserver>>>,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for CompositePathRegistry {
        async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
            panic!("workflow must use resolve_observed")
        }

        async fn resolve_observed(
            &self,
            id: &AgentId,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<Resolved, BridgeError> {
            self.resolutions.lock().unwrap().push(observer);
            Ok(Resolved {
                entry: Arc::new(minimal_entry(id)),
                backend: self.backend.clone(),
                lease: Box::new(NoopLease),
            })
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }

        fn bind_entry_use(&self, id: &AgentId) -> Option<BoundEntryUseV1> {
            let entry = Arc::new(minimal_entry(id));
            Some(BoundEntryUseV1 {
                entry: entry.clone(),
                lease: Box::new(NoopLease),
                use_token: bridge_core::ports::EntryUseTokenV1::new(Arc::new(()), &entry, 1),
            })
        }

        async fn resolve_bound(
            &self,
            _bound: &BoundEntryUseV1,
            _effect: &bridge_core::execution_policy::BoundProviderEffectV1,
            _observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<Arc<dyn AgentBackend>, BridgeError> {
            Ok(self.backend.clone())
        }

        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn invalidate(&self, _agent: &AgentId) {}

        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    struct SingleBackendRegistry {
        backend: Arc<dyn AgentBackend>,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for SingleBackendRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            Ok(Resolved {
                entry: Arc::new(minimal_entry(id)),
                backend: self.backend.clone(),
                lease: Box::new(NoopLease),
            })
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }

        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    struct CompositePathCleanup;

    #[async_trait::async_trait]
    impl NodeTurnCleanup for CompositePathCleanup {
        async fn on_exit(self: Box<Self>, _exit: NodeTurnExit) {}
    }

    struct CompositePathDispatcher {
        backend: Arc<CompositePathBackend>,
        checkouts: Mutex<Vec<Arc<dyn DiagnosticObserver>>>,
    }

    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for CompositePathDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            panic!("warm workflow must use checkout_observed")
        }

        async fn checkout_observed(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<NodeTurn, BridgeError> {
            self.checkouts.lock().unwrap().push(observer);
            Ok(NodeTurn {
                selection: None,
                backend: self.backend.clone(),
                session: SessionId::parse("workflow-observed-warm").unwrap(),
                seed: None,
                cleanup: Box::new(CompositePathCleanup),
            })
        }
    }
    pub(super) fn one_node_graph() -> Arc<WorkflowGraph> {
        one_node_graph_with_template("echo {{input}}")
    }

    fn one_node_graph_with_template(prompt_template: &str) -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("w").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: NodeId::parse("only").unwrap(),
                agent: AgentId::parse("codex").unwrap(),
                prompt_template: prompt_template.into(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        })
    }

    #[test]
    fn input_consumption_guard_detects_templates_that_use_input() {
        let graph = one_node_graph_with_template("please review {{input}}");
        assert!(graph_consumes_input(&graph));
        assert_eq!(input_consumption_error(&graph, "brief"), None);
    }

    #[test]
    fn input_consumption_guard_flags_nonempty_dropped_input() {
        let graph = one_node_graph_with_template("static prompt");
        let error = input_consumption_error(&graph, "brief").expect("dropped input error");
        assert!(error.contains("{{input}}"));
        assert!(error.contains("ignored"));
        assert_eq!(input_consumption_error(&graph, ""), None);
    }

    fn retry_graph(retry: Option<RetryPolicy>) -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("w").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: NodeId::parse("only").unwrap(),
                agent: AgentId::parse("codex").unwrap(),
                prompt_template: "echo {{input}}".into(),
                inputs: vec![],
                retry,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        })
    }

    fn retry_policy(max_attempts: u32, backoff_ms: u64) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            backoff_ms,
            backoff_cap_ms: None,
        }
    }

    fn usage(used: u64) -> UsageSnapshot {
        UsageSnapshot {
            used: Some(used),
            size: Some(10_000),
            cost: None,
            terminal: None,
            at_ms: used as i64,
        }
    }

    #[tokio::test]
    async fn cold_direct_workflow_threads_one_observer_and_preserves_one_rich_event() {
        let backend = Arc::new(CompositePathBackend::new(false));
        let registry = Arc::new(CompositePathRegistry {
            backend: backend.clone(),
            resolutions: Mutex::new(Vec::new()),
        });
        let diagnostic_factory = Arc::new(RecordingDiagnosticFactory::default());
        let rich_sink = Arc::new(RecordingRichSink::default());
        let context = WorkflowRunContext {
            task_id: Some(bridge_core::ids::TaskId::parse("correlation-only").unwrap()),
            make_rich_sink: Some(Arc::new(RecordingRichFactory {
                sink: rich_sink.clone(),
            })),
            ..WorkflowRunContext::default()
        };

        let events = WorkflowExecutor::new(registry.clone())
            .run_with_diagnostic_context(
                one_node_graph(),
                "input".into(),
                "direct-observed".into(),
                CancellationToken::new(),
                WorkflowDiagnosticContext::new(context, diagnostic_factory.clone()),
            )
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok));

        let made = diagnostic_factory.made.lock().unwrap();
        let resolutions = registry.resolutions.lock().unwrap();
        let prompts = backend.prompts.lock().unwrap();
        let cleanups = backend.cleanups.lock().unwrap();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].0, "only");
        assert_eq!(made[0].1, 1);
        assert_eq!(resolutions.len(), 1);
        assert_eq!(prompts.len(), 1);
        assert_eq!(cleanups.len(), 1);
        assert_eq!(cleanups[0].0, "forget");
        assert!(Arc::ptr_eq(&made[0].2, &resolutions[0]));
        assert!(Arc::ptr_eq(&made[0].2, &prompts[0]));
        assert!(Arc::ptr_eq(&made[0].2, &cleanups[0].1));
        assert_eq!(rich_sink.events.load(Ordering::SeqCst), 1);
        assert_eq!(rich_sink.flushes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cold_unknown_cleanup_survives_node_and_workflow_projection() {
        let backend = Arc::new(CompositePathBackend::with_cleanup_disposition(
            BackendCleanupDispositionV1::Unknown,
        ));
        let registry = Arc::new(CompositePathRegistry {
            backend,
            resolutions: Mutex::new(Vec::new()),
        });
        let diagnostic_factory = Arc::new(RecordingDiagnosticFactory::default());
        let run_spec = frozen_settlement_run_spec();
        let graph = Arc::new(run_spec.graph.clone());
        let context = WorkflowDiagnosticContext::new(
            WorkflowRunContext {
                session_cwd: run_spec.requested_session_cwd.clone(),
                ..WorkflowRunContext::default()
            },
            diagnostic_factory,
        )
        .with_frozen_run_spec(run_spec, None)
        .unwrap();

        let events = WorkflowExecutor::new(registry)
            .run_with_diagnostic_context(
                graph,
                "input".into(),
                "unknown-cleanup".into(),
                CancellationToken::new(),
                context,
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert!(events.iter().any(|event| matches!(
            event,
            WorkflowEvent::CleanupObserved {
                disposition: WorkflowCleanupDisposition::Unknown,
                ..
            }
        )));
        let terminal_json = events.iter().find_map(|event| match event {
            WorkflowEvent::NodeFinished { terminal_json, .. } => terminal_json.as_deref(),
            _ => None,
        });
        assert!(
            terminal_json.is_some_and(|json| json.contains("\"disposition\":\"unknown_legacy\"")),
            "protective cleanup must survive persisted node-terminal projection: {terminal_json:?}"
        );
    }

    #[tokio::test]
    async fn r2f0b_cold_workflow_marks_only_genuine_final_answer_as_deliverable() {
        let backend = Arc::new(CompositePathBackend::new(false));
        let registry = Arc::new(CompositePathRegistry {
            backend,
            resolutions: Mutex::new(Vec::new()),
        });
        let telemetry = Arc::new(
            bridge_core::attempt_activity::AttemptTelemetrySinkFactory::new("workflow-delivery"),
        );
        let context = WorkflowRunContext {
            make_rich_sink: Some(telemetry.clone()),
            ..WorkflowRunContext::default()
        };

        let events = WorkflowExecutor::new(registry)
            .run_with_context(
                one_node_graph(),
                "input".into(),
                "delivery-observed".into(),
                CancellationToken::new(),
                context,
            )
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok));

        let (capability, _, _, _, _, _, deliverable_final_present) = telemetry
            .evidence()
            .single_turn()
            .expect("one production provider turn");
        assert_eq!(
            capability,
            bridge_core::terminal_evidence::EvidenceCapability::Unsupported
        );
        assert!(deliverable_final_present);
    }

    #[tokio::test]
    async fn r2f0b_cold_workflow_commentary_never_proves_delivery_even_on_failure() {
        for stream_failure in [false, true] {
            let backend = Arc::new(CompositePathBackend::commentary_only(stream_failure));
            let registry = Arc::new(CompositePathRegistry {
                backend,
                resolutions: Mutex::new(Vec::new()),
            });
            let telemetry = Arc::new(
                bridge_core::attempt_activity::AttemptTelemetrySinkFactory::new(
                    "workflow-commentary",
                ),
            );
            let context = WorkflowRunContext {
                make_rich_sink: Some(telemetry.clone()),
                ..WorkflowRunContext::default()
            };

            let _events = WorkflowExecutor::new(registry)
                .run_with_context(
                    one_node_graph(),
                    "input".into(),
                    format!("commentary-{stream_failure}"),
                    CancellationToken::new(),
                    context,
                )
                .collect::<Vec<_>>()
                .await;
            let (_, _, _, _, _, _, deliverable_final_present) = telemetry
                .evidence()
                .single_turn()
                .expect("one production provider turn");
            assert!(!deliverable_final_present);
        }
    }

    #[tokio::test]
    async fn cold_retry_mints_one_observer_per_attempt_without_duplicating_rich_events() {
        let backend = Arc::new(CompositePathBackend::new(true));
        let registry = Arc::new(CompositePathRegistry {
            backend: backend.clone(),
            resolutions: Mutex::new(Vec::new()),
        });
        let diagnostic_factory = Arc::new(RecordingDiagnosticFactory::default());
        let rich_sink = Arc::new(RecordingRichSink::default());
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(RecordingRichFactory {
                sink: rich_sink.clone(),
            })),
            ..WorkflowRunContext::default()
        };

        let events = WorkflowExecutor::new(registry.clone())
            .run_with_diagnostic_context(
                retry_graph(Some(retry_policy(2, 0))),
                "input".into(),
                "retry-observed".into(),
                CancellationToken::new(),
                WorkflowDiagnosticContext::new(context, diagnostic_factory.clone()),
            )
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok));

        let made = diagnostic_factory.made.lock().unwrap();
        let resolutions = registry.resolutions.lock().unwrap();
        let prompts = backend.prompts.lock().unwrap();
        let cleanups = backend.cleanups.lock().unwrap();
        assert_eq!(
            made.iter()
                .map(|(_, attempt, _)| *attempt)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(resolutions.len(), 2);
        assert_eq!(prompts.len(), 2);
        assert_eq!(
            cleanups
                .iter()
                .map(|(action, _)| *action)
                .collect::<Vec<_>>(),
            ["release", "forget"]
        );
        for index in 0..2 {
            assert!(Arc::ptr_eq(&made[index].2, &resolutions[index]));
            assert!(Arc::ptr_eq(&made[index].2, &prompts[index]));
            assert!(Arc::ptr_eq(&made[index].2, &cleanups[index].1));
        }
        assert_eq!(rich_sink.events.load(Ordering::SeqCst), 1);
        assert_eq!(rich_sink.flushes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn warm_workflow_threads_checkout_observer_and_preserves_one_rich_event() {
        let backend = Arc::new(CompositePathBackend::new(false));
        let dispatcher = Arc::new(CompositePathDispatcher {
            backend: backend.clone(),
            checkouts: Mutex::new(Vec::new()),
        });
        let diagnostic_factory = Arc::new(RecordingDiagnosticFactory::default());
        let rich_sink = Arc::new(RecordingRichSink::default());
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(RecordingRichFactory {
                sink: rich_sink.clone(),
            })),
            ..WorkflowRunContext::default()
        };

        let events = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: HashMap::new(),
        }))
        .run_with_diagnostic_context_and_dispatcher(
            one_node_graph(),
            "input".into(),
            "warm-observed".into(),
            CancellationToken::new(),
            WorkflowDiagnosticContext::new(context, diagnostic_factory.clone()),
            dispatcher.clone(),
        )
        .collect::<Vec<_>>()
        .await;
        assert!(events.iter().all(Result::is_ok));

        let made = diagnostic_factory.made.lock().unwrap();
        let checkouts = dispatcher.checkouts.lock().unwrap();
        let prompts = backend.prompts.lock().unwrap();
        assert_eq!(made.len(), 1);
        assert_eq!(checkouts.len(), 1);
        assert_eq!(prompts.len(), 1);
        assert!(Arc::ptr_eq(&made[0].2, &checkouts[0]));
        assert!(Arc::ptr_eq(&made[0].2, &prompts[0]));
        assert_eq!(rich_sink.events.load(Ordering::SeqCst), 1);
        assert_eq!(rich_sink.flushes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn existing_task_journal_factory_drives_warm_dispatcher_diagnostics() {
        use bridge_core::diagnostics::{
            DiagnosticEvent, DiagnosticPhase, DiagnosticRedactor, PersistedPhaseTransition,
            PersistedPhaseTransitionInput, PhaseStatus, TaskJournalDiagnosticObserverFactory,
        };
        use bridge_core::ids::{OperationId, TaskId};
        use bridge_core::task_store::{MemoryTaskStore, TaskRecord, TaskRecordStatus, TaskStore};

        fn event(status: PhaseStatus) -> DiagnosticEvent {
            DiagnosticEvent::new(
                PersistedPhaseTransition::build(
                    PersistedPhaseTransitionInput {
                        phase: DiagnosticPhase::Resolve,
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

        struct JournalDispatcher {
            backend: Arc<CompositePathBackend>,
        }

        #[async_trait::async_trait]
        impl WorkflowNodeDispatcher for JournalDispatcher {
            async fn checkout(
                &self,
                _wf_id: &str,
                _node: &WorkflowNode,
                _run_id: &str,
                _ctx: &WorkflowRunContext,
            ) -> Result<NodeTurn, BridgeError> {
                panic!("journal warm workflow must use checkout_observed")
            }

            async fn checkout_observed(
                &self,
                _wf_id: &str,
                _node: &WorkflowNode,
                _run_id: &str,
                _ctx: &WorkflowRunContext,
                observer: Arc<dyn DiagnosticObserver>,
            ) -> Result<NodeTurn, BridgeError> {
                observer.record(event(PhaseStatus::Started)).await?;
                observer.record(event(PhaseStatus::Completed)).await?;
                Ok(NodeTurn {
                    selection: None,
                    backend: self.backend.clone(),
                    session: SessionId::parse("workflow-journal-warm").unwrap(),
                    seed: None,
                    cleanup: Box::new(CompositePathCleanup),
                })
            }
        }

        let store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-journal-warm").unwrap();
        store
            .create(&TaskRecord {
                id: task.clone(),
                workflow: "w".into(),
                status: TaskRecordStatus::Working,
                result: None,
                error: None,
                created_ms: 1,
                updated_ms: 1,
                last_artifact_ms: None,
                input: "input".into(),
                workflow_spec_json: None,
                resume_attempts: 0,
                session_cwd: None,
                batch_id: None,
                item_id: None,
                artifacts_purged_at: None,
            })
            .await
            .unwrap();
        let factory: Arc<dyn DiagnosticObserverFactory> = Arc::new(
            TaskJournalDiagnosticObserverFactory::new(
                store.clone(),
                task.clone(),
                OperationId::parse("op-task-journal-warm").unwrap(),
            )
            .await
            .unwrap(),
        );
        let context = WorkflowRunContext {
            task_id: Some(task.clone()),
            ..WorkflowRunContext::default()
        };
        let backend = Arc::new(CompositePathBackend::new(false));

        let events = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: HashMap::new(),
        }))
        .run_with_diagnostic_context_and_dispatcher(
            one_node_graph(),
            "input".into(),
            "journal-warm".into(),
            CancellationToken::new(),
            WorkflowDiagnosticContext::new(context, factory),
            Arc::new(JournalDispatcher { backend }),
        )
        .collect::<Vec<_>>()
        .await;
        assert!(events.iter().all(Result::is_ok));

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
    async fn renders_body_as_input_and_task_tokens() {
        let body = "# T\n\n## Description\nBuild it.\n\n## Acceptance Criteria\n- Works\n\n## Files\n- a.rs\n";
        let input = format!("---\ntask-type: implement\n---\n{body}");
        let rec = Arc::new(Rec::default());
        let reg = Arc::new(FakeRegistry {
            backends: [("codex".to_string(), ("OK".to_string(), rec.clone()))].into(),
        });
        let ex = WorkflowExecutor::new(reg);

        let events: Vec<_> = ex
            .run(
                one_node_graph_with_template("{{input}}::{{task.files}}::{{task.spec_refs}}"),
                input,
                "r".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        assert!(matches!(
            events.last(),
            Some(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output
            }) if output == "OK"
        ));
        let prompt = &rec.prompts.lock().unwrap()[0];
        assert_eq!(prompt, &format!("{body}::- a.rs\n::"));
    }

    #[tokio::test]
    async fn bare_input_is_freeform_no_task_tokens() {
        let rec = Arc::new(Rec::default());
        let reg = Arc::new(FakeRegistry {
            backends: [("codex".to_string(), ("OK".to_string(), rec.clone()))].into(),
        });
        let ex = WorkflowExecutor::new(reg);

        let events: Vec<_> = ex
            .run(
                one_node_graph_with_template("{{input}}::{{task.files}}"),
                "plain task".into(),
                "r".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        assert!(matches!(
            events.last(),
            Some(WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output
            }) if output == "OK"
        ));
        assert_eq!(rec.prompts.lock().unwrap()[0], "plain task::{{task.files}}");
    }

    #[tokio::test]
    async fn present_invalid_yields_failed_terminal() {
        let input =
            "---\ntask-type: implement\n---\n# T\n\n## Description\nBuild it.\n".to_string();
        let rec = Arc::new(Rec::default());
        let reg = Arc::new(FakeRegistry {
            backends: [("codex".to_string(), ("OK".to_string(), rec.clone()))].into(),
        });
        let ex = WorkflowExecutor::new(reg);

        let events: Vec<_> = ex
            .run(
                one_node_graph_with_template("{{input}}"),
                input,
                "r".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            WorkflowEvent::CleanupObserved {
                disposition: WorkflowCleanupDisposition::NotNeeded,
                duration_ms: 0
            }
        ));
        assert!(matches!(
            &events[1],
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Failed,
                output
            } if output.contains("task-spec schema")
        ));
        assert!(
            rec.prompts.lock().unwrap().is_empty(),
            "present-invalid input must fail before spawning any node"
        );
    }

    #[derive(Clone)]
    enum RetryBehavior {
        SucceedsAfterInvalidates {
            required_invalidates: usize,
        },
        AlwaysTimedOutWithUsage {
            final_generation: usize,
            first_usage: UsageSnapshot,
            final_usage: UsageSnapshot,
        },
        NonTransientPrompt,
        ConfigInvalid,
        UsageThenPending {
            usage: UsageSnapshot,
            usage_notify: Arc<tokio::sync::Notify>,
        },
        /// `prompt` is entered and never yields a stream — the state the cold PROMPT-OPEN
        /// cancellation site exists for. Nothing else in this harness can reach it, because every
        /// other behaviour returns a stream immediately.
        PromptOpenPending {
            open_notify: Arc<tokio::sync::Notify>,
        },
    }

    #[derive(Default)]
    struct RetryRec {
        resolve_count: AtomicUsize,
        invalidate_count: AtomicUsize,
        configure_count: AtomicUsize,
        prompt_count: AtomicUsize,
        release_count: AtomicUsize,
        forget_count: AtomicUsize,
        prompt_notify: tokio::sync::Notify,
        invalidate_notify: tokio::sync::Notify,
        /// The ORDER in which this backend saw the R2f1b preservation barrier and each session
        /// death signal — the slice-2c1 witness at the executor's own call sites.
        order: Mutex<Vec<&'static str>>,
        /// Fires once a hanging prompt has been entered, so a test can cancel at the exact point
        /// the enumerated site is reachable.
        prompt_open_notify: Arc<tokio::sync::Notify>,
    }

    struct RetryBackend {
        behavior: RetryBehavior,
        generation: usize,
        rec: Arc<RetryRec>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for RetryBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.rec.prompt_count.fetch_add(1, Ordering::SeqCst);
            self.rec.prompt_notify.notify_waiters();
            match &self.behavior {
                RetryBehavior::SucceedsAfterInvalidates {
                    required_invalidates,
                } => {
                    if self.generation < *required_invalidates {
                        Err(BridgeError::AgentOverloaded)
                    } else {
                        Ok(Box::pin(tokio_stream::iter(vec![
                            Ok(Update::Text("OK".into())),
                            Ok(Update::Done {
                                stop_reason: "end_turn".into(),
                                prefix_attestation: Default::default(),
                            }),
                        ])))
                    }
                }
                RetryBehavior::AlwaysTimedOutWithUsage {
                    final_generation,
                    first_usage,
                    final_usage,
                } => {
                    let usage = if self.generation == *final_generation {
                        final_usage.clone()
                    } else {
                        first_usage.clone()
                    };
                    Ok(Box::pin(tokio_stream::iter(vec![
                        Ok(Update::Usage(usage)),
                        Err(BridgeError::AgentTimedOut),
                    ])))
                }
                RetryBehavior::NonTransientPrompt => Err(BridgeError::PermissionDenied),
                RetryBehavior::ConfigInvalid => Ok(Box::pin(tokio_stream::iter(Vec::<
                    Result<Update, BridgeError>,
                >::new(
                )))),
                RetryBehavior::UsageThenPending {
                    usage,
                    usage_notify,
                } => {
                    let usage = usage.clone();
                    let usage_notify = usage_notify.clone();
                    Ok(Box::pin(
                        futures::stream::once(async move {
                            usage_notify.notify_waiters();
                            Ok(Update::Usage(usage))
                        })
                        .chain(futures::stream::pending()),
                    ))
                }
                RetryBehavior::PromptOpenPending { open_notify } => {
                    open_notify.notify_waiters();
                    std::future::pending::<()>().await;
                    unreachable!("a pending prompt-open never returns")
                }
            }
        }

        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            self.rec.order.lock().unwrap().push("cancel");
            Ok(())
        }

        async fn preserve_checkout_v1(
            &self,
            _s: &SessionId,
            _reason: CheckoutPreservationReasonV1,
        ) -> CheckoutPreservationV1 {
            self.rec.order.lock().unwrap().push("preserve");
            CheckoutPreservationV1::Preserved
        }

        async fn configure_session(
            &self,
            _s: &SessionId,
            _spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            self.rec.configure_count.fetch_add(1, Ordering::SeqCst);
            if matches!(&self.behavior, RetryBehavior::ConfigInvalid) {
                Err(BridgeError::ConfigInvalid {
                    reason: "invalid test config".into(),
                })
            } else {
                Ok(())
            }
        }

        async fn forget_session(&self, _s: &SessionId) {
            self.rec.forget_count.fetch_add(1, Ordering::SeqCst);
            self.rec.order.lock().unwrap().push("forget");
        }

        async fn release_session(&self, _s: &SessionId) {
            self.rec.release_count.fetch_add(1, Ordering::SeqCst);
            self.rec.order.lock().unwrap().push("release");
        }
    }

    struct RetryRegistry {
        behavior: RetryBehavior,
        rec: Arc<RetryRec>,
    }

    // ---- slice 2c1: §5.1 step 6 barrier placement (R-8) --------------------------------------

    /// `preservation_precedes_cancel_observed_at_every_enumerated_entry`, part 1 of 4 —
    /// the PREFLIGHT entry of the R-11 fan-in.
    ///
    /// Every one of these four tests asserts the same shape: the backend saw `preserve` BEFORE it
    /// saw the death signal that follows it at that site. Each drives the real executor code path,
    /// not a helper, because the property R-8 states is about where the call sits relative to
    /// `cancel_observed` — which is exactly what a helper-level test cannot observe.
    ///
    /// Discriminates the "put the barrier inside `run_cleanup_flight`" design R-8 rejects: with
    /// that placement the recorded order at every one of these sites is cancel-then-preserve, or
    /// forget-then-preserve, i.e. the preservation happens after the signal it must precede.
    #[tokio::test]
    async fn preservation_precedes_cancel_observed_at_the_preflight_entry() {
        let rec = Arc::new(RetryRec::default());
        let backend: Arc<dyn AgentBackend> = Arc::new(RetryBackend {
            behavior: RetryBehavior::NonTransientPrompt,
            generation: 0,
            rec: rec.clone(),
        });
        let observer: Arc<dyn DiagnosticObserver> =
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default());
        let node = NodeId::parse("preflight-node").unwrap();
        let session = SessionId::parse("preflight-session").unwrap();
        let tracker = WorkflowCleanupTracker::default();

        cancel_and_forget_preflight_session(&node, &backend, &session, &observer, &tracker).await;

        assert_eq!(
            rec.order.lock().unwrap().as_slice(),
            ["preserve", "cancel", "forget"],
            "the preflight teardown must preserve before it cancels"
        );
    }

    /// Part 2 of 4 — the cold PROMPT-OPEN cancellation site (`executor.rs`, the `cancel.cancelled()`
    /// arm of the prompt-open `select!`). The prompt is entered and never yields a stream, which is
    /// the only state that reaches this arm.
    #[tokio::test]
    async fn preservation_precedes_cancel_observed_at_the_cold_prompt_open_cancellation() {
        let rec = Arc::new(RetryRec::default());
        let cancel = CancellationToken::new();
        let open_notify = rec.prompt_open_notify.clone();
        let run = tokio::spawn(run_retry_case(
            RetryBehavior::PromptOpenPending {
                open_notify: open_notify.clone(),
            },
            None,
            cancel.clone(),
            rec.clone(),
        ));

        tokio::time::timeout(std::time::Duration::from_secs(2), open_notify.notified())
            .await
            .expect("the prompt must be entered before we cancel");
        cancel.cancel();
        let events = tokio::time::timeout(std::time::Duration::from_secs(2), run)
            .await
            .expect("prompt-open cancellation must settle promptly")
            .unwrap();

        let (ok, output, _usage) = only_node_finished(&events);
        assert!(!*ok);
        assert_eq!(output, "[node only canceled]");
        assert_eq!(
            rec.order.lock().unwrap().as_slice(),
            ["preserve", "cancel", "forget"],
            "prompt-open cancellation must preserve before it cancels"
        );
    }

    /// Part 3 of 4 — the cold DRAIN cancellation site. The stream yields once and then hangs, so
    /// the cancel lands inside the drain loop rather than at prompt-open.
    #[tokio::test]
    async fn preservation_precedes_cancel_observed_at_the_cold_drain_cancellation() {
        let rec = Arc::new(RetryRec::default());
        let cancel = CancellationToken::new();
        let usage_notify = Arc::new(tokio::sync::Notify::new());
        let run = tokio::spawn(run_retry_case(
            RetryBehavior::UsageThenPending {
                usage: usage(616),
                usage_notify: usage_notify.clone(),
            },
            None,
            cancel.clone(),
            rec.clone(),
        ));

        tokio::time::timeout(std::time::Duration::from_secs(2), usage_notify.notified())
            .await
            .expect("backend should emit usage before hanging");
        cancel.cancel();
        let events = tokio::time::timeout(std::time::Duration::from_secs(2), run)
            .await
            .expect("drain cancellation must settle promptly")
            .unwrap();

        let (ok, _output, _usage) = only_node_finished(&events);
        assert!(!*ok);
        assert_eq!(
            rec.order.lock().unwrap().as_slice(),
            ["preserve", "cancel", "forget"],
            "drain cancellation must preserve before it cancels"
        );
    }

    /// Part 4 of 4 — the RICH-FLUSH FAILURE destroy site, the one cold exit with NO preceding
    /// `cancel_observed` at all. Its death signal is the cold cleanup itself, so the recorded
    /// order is preserve-then-forget with no cancel between them, and a barrier that only ever
    /// ran "before `cancel_observed`" would never run here.
    ///
    /// It is also the only enumerated site whose trigger is a node FAILURE rather than a
    /// cancellation, which is why the reason cannot be inferred inside the backend.
    #[tokio::test]
    async fn preservation_precedes_the_teardown_at_the_cold_rich_flush_failure_site() {
        let rec = Arc::new(RetryRec::default());
        let rich_sink = Arc::new(FailingRichSink::default());
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(FailingRichFactory {
                sink: rich_sink.clone(),
            })),
            ..WorkflowRunContext::default()
        };
        let ex = WorkflowExecutor::new(Arc::new(RetryRegistry {
            behavior: RetryBehavior::SucceedsAfterInvalidates {
                required_invalidates: 0,
            },
            rec: rec.clone(),
        }));

        let events: Vec<_> = ex
            .run_with_context(
                retry_graph(None),
                "DIFF".into(),
                "run1".into(),
                CancellationToken::new(),
                context,
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        let (ok, output, _usage) = only_node_finished(&events);
        assert!(!*ok);
        assert!(
            output.contains("rich-flush failed"),
            "this test must land on the rich-flush arm, got {output}"
        );
        assert_eq!(rich_sink.flushes.load(Ordering::SeqCst), 1);
        assert_eq!(
            rec.order.lock().unwrap().as_slice(),
            ["preserve", "forget"],
            "the no-cancel destroy site must still preserve before it tears the session down"
        );
    }

    /// Task G characterization: provider acceptance followed by persistence failure was already
    /// fatal on the frozen input. A configured retry policy must not turn that accepted turn into
    /// a second provider dispatch.
    #[tokio::test]
    async fn task_g_post_acceptance_persistence_failure_is_fatal_and_nonretryable() {
        let rec = Arc::new(RetryRec::default());
        let rich_sink = Arc::new(FailingRichSink::default());
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(FailingRichFactory {
                sink: rich_sink.clone(),
            })),
            ..WorkflowRunContext::default()
        };
        let ex = WorkflowExecutor::new(Arc::new(RetryRegistry {
            behavior: RetryBehavior::SucceedsAfterInvalidates {
                required_invalidates: 0,
            },
            rec: rec.clone(),
        }));

        let events = ex
            .run_with_context(
                retry_graph(Some(retry_policy(3, 0))),
                "DIFF".into(),
                "task-g-persistence".into(),
                CancellationToken::new(),
                context,
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .expect("persistence failure is a node terminal, not an executor error");
        let (ok, output, _usage) = only_node_finished(&events);

        assert!(!*ok);
        assert!(output.contains("rich-flush failed"), "{output}");
        assert_eq!(rich_sink.flushes.load(Ordering::SeqCst), 1);
        assert_eq!(rec.resolve_count.load(Ordering::SeqCst), 1);
        assert_eq!(rec.prompt_count.load(Ordering::SeqCst), 1);
        assert_eq!(rec.invalidate_count.load(Ordering::SeqCst), 0);
    }

    /// Repair RC — the outcome→disposition mapping ITSELF, as a table. This is the centralization
    /// point the repair exists to create: one enum, one `preservation_reason`, and every cold exit
    /// site names its variant instead of each site deciding for itself.
    ///
    /// `Success => None` is the assertion that matters most. A "preserve on success" arm would
    /// terminalize a healthy node's checkout and take the disposition decision away from the
    /// workflow-level owner (2c2), which is precisely what §5.1 reserves.
    #[test]
    fn the_cold_exit_disposition_mapping_preserves_only_non_success_exits() {
        assert_eq!(ColdExitV1::Success.preservation_reason(), None);
        assert_eq!(
            ColdExitV1::Failure.preservation_reason(),
            Some(CheckoutPreservationReasonV1::NodeFailure)
        );
        assert_eq!(
            ColdExitV1::Cancellation.preservation_reason(),
            Some(CheckoutPreservationReasonV1::Cancellation)
        );
    }

    /// Repair RC, family 1 of 3 — CONFIGURE FAILURE. A non-transient configure error breaks the
    /// attempt fatally, and its only session signal is the cold cleanup, so preservation must
    /// precede that cleanup.
    ///
    /// Before this repair the site reached `cleanup_cold_session` with the cell at `Reclaim`, so
    /// the flight-side barrier no-opped and the checkout was retained as `LiveProtected` with no
    /// claim beside it — recoverable work an R2f2 disposition could not attribute to anything.
    #[tokio::test]
    async fn preservation_precedes_the_teardown_at_the_configure_failure_exit() {
        let rec = Arc::new(RetryRec::default());

        let events = run_retry_case(
            RetryBehavior::ConfigInvalid,
            None,
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, _output, _usage) = only_node_finished(&events);
        assert!(!*ok);
        assert_eq!(
            rec.order.lock().unwrap().as_slice(),
            ["preserve", "forget"],
            "a configure failure must preserve before its cold teardown"
        );
    }

    /// Repair RC, family 2 of 3 — PROMPT FAILURE (non-transient, no retry policy).
    #[tokio::test]
    async fn preservation_precedes_the_teardown_at_the_prompt_failure_exit() {
        let rec = Arc::new(RetryRec::default());

        let events = run_retry_case(
            RetryBehavior::NonTransientPrompt,
            None,
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, _output, _usage) = only_node_finished(&events);
        assert!(!*ok);
        assert_eq!(
            rec.order.lock().unwrap().as_slice(),
            ["preserve", "forget"],
            "a prompt failure must preserve before its cold teardown"
        );
    }

    /// Repair RC, family 3 of 3 — TRANSIENT failure with retries. Every attempt's teardown is a
    /// non-success exit, so every one of them preserves first; the interleaving is what the
    /// exact-sequence assertion pins.
    ///
    /// This family also covers the `cleanup_allows_retry` sites specifically, which are the ones
    /// whose result feeds the NEXT attempt's admission — a barrier that failed the cleanup, or ran
    /// after it, would change retry behaviour rather than merely losing evidence.
    #[tokio::test]
    async fn preservation_precedes_every_transient_attempts_teardown() {
        let rec = Arc::new(RetryRec::default());

        let events = run_retry_case(
            RetryBehavior::AlwaysTimedOutWithUsage {
                final_generation: usize::MAX,
                first_usage: usage(444),
                final_usage: usage(555),
            },
            Some(retry_policy(2, 1)),
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, _output, _usage) = only_node_finished(&events);
        assert!(!*ok);
        let order = rec.order.lock().unwrap().clone();
        assert!(
            !order.is_empty() && order.len() % 2 == 0,
            "each attempt contributes a preserve and a teardown: {order:?}"
        );
        for pair in order.chunks(2) {
            assert_eq!(
                pair[0], "preserve",
                "every attempt's teardown must be preceded by a preservation: {order:?}"
            );
            assert!(
                pair[1] == "forget" || pair[1] == "release",
                "unexpected signal in {order:?}"
            );
        }
    }

    /// The CONTROL for all four: a node that finishes normally must NOT invoke the barrier.
    /// §5.1 is explicit that a node-local success is not a checkout disposition, so a barrier that
    /// fired on every exit would terminalize live checkouts that the workflow-level disposition
    /// (2c2) is entitled to reclaim.
    #[tokio::test]
    async fn a_normal_node_exit_never_invokes_the_preservation_barrier() {
        let rec = Arc::new(RetryRec::default());

        let events = run_retry_case(
            RetryBehavior::SucceedsAfterInvalidates {
                required_invalidates: 0,
            },
            None,
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, _output, _usage) = only_node_finished(&events);
        assert!(*ok);
        assert!(
            !rec.order.lock().unwrap().contains(&"preserve"),
            "a successful node must not request preservation"
        );
    }

    #[async_trait::async_trait]
    impl AgentRegistry for RetryRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            self.rec.resolve_count.fetch_add(1, Ordering::SeqCst);
            let generation = self.rec.invalidate_count.load(Ordering::SeqCst);
            Ok(Resolved {
                entry: Arc::new(minimal_entry(id)),
                backend: Arc::new(RetryBackend {
                    behavior: self.behavior.clone(),
                    generation,
                    rec: self.rec.clone(),
                }),
                lease: Box::new(NoopLease),
            })
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }

        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn invalidate(&self, _agent: &AgentId) {
            self.rec.invalidate_count.fetch_add(1, Ordering::SeqCst);
            self.rec.invalidate_notify.notify_waiters();
        }

        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    async fn run_retry_case(
        behavior: RetryBehavior,
        retry: Option<RetryPolicy>,
        cancel: CancellationToken,
        rec: Arc<RetryRec>,
    ) -> Vec<WorkflowEvent> {
        let ex = WorkflowExecutor::new(Arc::new(RetryRegistry { behavior, rec }));
        ex.run(retry_graph(retry), "DIFF".into(), "run1".into(), cancel)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect()
    }

    fn only_node_finished(events: &[WorkflowEvent]) -> (&bool, &String, &Option<UsageSnapshot>) {
        match events
            .iter()
            .find(|e| matches!(e, WorkflowEvent::NodeFinished { .. }))
            .unwrap()
        {
            WorkflowEvent::NodeFinished {
                ok, output, usage, ..
            } => (ok, output, usage),
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn retry_succeeds_after_transient_failures() {
        let rec = Arc::new(RetryRec::default());
        let events = run_retry_case(
            RetryBehavior::SucceedsAfterInvalidates {
                required_invalidates: 2,
            },
            Some(retry_policy(3, 0)),
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, output, usage) = only_node_finished(&events);
        assert!(*ok, "node should recover after retry: {output}");
        assert_eq!(output, "OK");
        assert_eq!(usage, &None);
        assert_eq!(rec.resolve_count.load(Ordering::SeqCst), 3);
        assert_eq!(rec.invalidate_count.load(Ordering::SeqCst), 2);
        assert_eq!(rec.release_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retry_exhausts_then_degrades_with_last_usage() {
        let rec = Arc::new(RetryRec::default());
        let final_usage = usage(777);
        let events = run_retry_case(
            RetryBehavior::AlwaysTimedOutWithUsage {
                final_generation: 1,
                first_usage: usage(111),
                final_usage: final_usage.clone(),
            },
            Some(retry_policy(2, 0)),
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, output, reported_usage) = only_node_finished(&events);
        assert!(!*ok, "exhausted retry must degrade");
        assert!(
            output.contains("after 2 attempts"),
            "unexpected retry marker: {output}"
        );
        assert_eq!(reported_usage, &Some(final_usage));
        assert_eq!(rec.resolve_count.load(Ordering::SeqCst), 2);
        assert_eq!(rec.invalidate_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn non_transient_fails_without_retry() {
        let rec = Arc::new(RetryRec::default());
        let events = run_retry_case(
            RetryBehavior::NonTransientPrompt,
            Some(retry_policy(3, 0)),
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, output, _) = only_node_finished(&events);
        assert!(!*ok);
        assert!(
            output.contains("PermissionDenied"),
            "unexpected non-transient marker: {output}"
        );
        assert_eq!(rec.resolve_count.load(Ordering::SeqCst), 1);
        assert_eq!(rec.invalidate_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn no_retry_policy_is_single_attempt() {
        let rec = Arc::new(RetryRec::default());
        let events = run_retry_case(
            RetryBehavior::AlwaysTimedOutWithUsage {
                final_generation: 0,
                first_usage: usage(222),
                final_usage: usage(333),
            },
            None,
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, output, _) = only_node_finished(&events);
        assert!(!*ok);
        assert!(
            output.contains("AgentTimedOut"),
            "single-attempt path should keep today's marker: {output}"
        );
        assert!(
            !output.contains("after 1 attempts"),
            "retry marker must stay disabled when retry is None: {output}"
        );
        assert_eq!(rec.resolve_count.load(Ordering::SeqCst), 1);
        assert_eq!(rec.invalidate_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancel_mid_backoff_aborts_retry() {
        let rec = Arc::new(RetryRec::default());
        let cancel = CancellationToken::new();
        let run = tokio::spawn(run_retry_case(
            RetryBehavior::AlwaysTimedOutWithUsage {
                final_generation: usize::MAX,
                first_usage: usage(444),
                final_usage: usage(555),
            },
            Some(retry_policy(5, 60_000)),
            cancel.clone(),
            rec.clone(),
        ));

        while rec.invalidate_count.load(Ordering::SeqCst) == 0 {
            rec.invalidate_notify.notified().await;
        }
        cancel.cancel();
        let events = tokio::time::timeout(std::time::Duration::from_secs(2), run)
            .await
            .expect("cancel must abort retry backoff promptly")
            .unwrap();
        let (ok, output, usage) = only_node_finished(&events);
        assert!(!*ok);
        assert_eq!(output, "[node only canceled]");
        assert_eq!(usage, &None);
        assert_eq!(rec.resolve_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn drain_cancel_preserves_usage_without_retry_policy() {
        let rec = Arc::new(RetryRec::default());
        let cancel = CancellationToken::new();
        let usage_notify = Arc::new(tokio::sync::Notify::new());
        let observed_usage = usage(616);
        let run = tokio::spawn(run_retry_case(
            RetryBehavior::UsageThenPending {
                usage: observed_usage.clone(),
                usage_notify: usage_notify.clone(),
            },
            None,
            cancel.clone(),
            rec.clone(),
        ));

        tokio::time::timeout(std::time::Duration::from_secs(2), usage_notify.notified())
            .await
            .expect("backend should emit usage before hanging");
        cancel.cancel();

        let events = tokio::time::timeout(std::time::Duration::from_secs(2), run)
            .await
            .expect("cancel must end the hanging drain promptly")
            .unwrap();
        let (ok, output, reported_usage) = only_node_finished(&events);
        assert!(!*ok);
        assert_eq!(output, "[node only canceled]");
        assert_eq!(reported_usage, &Some(observed_usage));
        assert_eq!(rec.invalidate_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dropped_mid_retry_emits_no_checkpoint() {
        let rec = Arc::new(RetryRec::default());
        let ex = WorkflowExecutor::new(Arc::new(RetryRegistry {
            behavior: RetryBehavior::AlwaysTimedOutWithUsage {
                final_generation: usize::MAX,
                first_usage: usage(444),
                final_usage: usage(555),
            },
            rec: rec.clone(),
        }));
        let mut stream = ex.run(
            retry_graph(Some(retry_policy(5, 60_000))),
            "DIFF".into(),
            "run1".into(),
            CancellationToken::new(),
        );

        let first = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("executor should emit NodeStarted before retry backoff")
            .expect("stream should yield NodeStarted")
            .expect("NodeStarted should be Ok");
        assert!(
            matches!(first, WorkflowEvent::NodeStarted { .. }),
            "first event should be NodeStarted, got {first:?}"
        );
        let mut seen = vec![first];

        let next = stream.next();
        tokio::pin!(next);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if rec.invalidate_count.load(Ordering::SeqCst) > 0 {
                    break;
                }
                tokio::select! {
                    item = &mut next => {
                        let event = item
                            .expect("stream should remain open before retry backoff")
                            .expect("workflow event should be Ok before retry backoff");
                        seen.push(event);
                    }
                    _ = rec.invalidate_notify.notified() => {}
                }
            }
        })
        .await
        .expect("retry path should invalidate before the long backoff");

        // `next` is a `Pin<&mut Next>`; dropping it is a no-op for Drop but ends the borrow of
        // `stream` (NLL last-use) so `stream` itself can be dropped to simulate the crash.
        #[allow(clippy::drop_non_drop)]
        drop(next);
        drop(stream);

        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, WorkflowEvent::NodeFinished { .. })),
            "dropping the stream mid-backoff must not record NodeFinished"
        );
        assert_eq!(rec.resolve_count.load(Ordering::SeqCst), 1);
        assert_eq!(rec.invalidate_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            rec.prompt_count.load(Ordering::SeqCst),
            1,
            "dropping the stream mid-backoff must not run another prompt"
        );
    }

    #[tokio::test]
    async fn retry_enabled_config_invalid_fails_fast() {
        let rec = Arc::new(RetryRec::default());
        let events = run_retry_case(
            RetryBehavior::ConfigInvalid,
            Some(retry_policy(3, 0)),
            CancellationToken::new(),
            rec.clone(),
        )
        .await;

        let (ok, output, _) = only_node_finished(&events);
        assert!(!*ok);
        assert!(
            output.starts_with("[node only failed: configure "),
            "unexpected configure marker: {output}"
        );
        assert_eq!(rec.configure_count.load(Ordering::SeqCst), 1);
        assert_eq!(rec.prompt_count.load(Ordering::SeqCst), 0);
        assert_eq!(rec.invalidate_count.load(Ordering::SeqCst), 0);
    }

    struct SequenceBackend {
        replies: Mutex<std::collections::VecDeque<Vec<Result<Update, BridgeError>>>>,
        rec: Arc<Rec>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for SequenceBackend {
        async fn prompt(
            &self,
            session: &SessionId,
            parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.rec
                .prompts
                .lock()
                .unwrap()
                .push(parts.iter().map(|p| p.text.clone()).collect());
            self.rec.prompt_parts.lock().unwrap().push(parts);
            self.rec
                .prompt_sessions
                .lock()
                .unwrap()
                .push(session.clone());
            let updates = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted reply for prompt");
            Ok(Box::pin(tokio_stream::iter(updates)))
        }

        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn configure_session(
            &self,
            _s: &SessionId,
            _spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            *self.rec.configured.lock().unwrap() = true;
            Ok(())
        }

        async fn forget_session(&self, _s: &SessionId) {
            *self.rec.forgets.lock().unwrap() += 1;
        }
    }

    struct SharedBackendRegistry {
        entry: bridge_core::domain::AgentEntry,
        backend: Arc<dyn AgentBackend>,
        invalidates: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for SharedBackendRegistry {
        async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
            Ok(Resolved {
                entry: Arc::new(self.entry.clone()),
                backend: self.backend.clone(),
                lease: Box::new(NoopLease),
            })
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }

        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn invalidate(&self, _agent: &AgentId) {
            self.invalidates.fetch_add(1, Ordering::SeqCst);
        }

        fn entry_snapshot(&self, _id: &AgentId) -> Option<Arc<AgentEntry>> {
            Some(Arc::new(self.entry.clone()))
        }

        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    fn done_only() -> Vec<Result<Update, BridgeError>> {
        vec![Ok(Update::Done {
            stop_reason: "end_turn".into(),
            prefix_attestation: Default::default(),
        })]
    }

    fn text_done(text: &str) -> Vec<Result<Update, BridgeError>> {
        vec![
            Ok(Update::Text(text.into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]
    }

    fn node_finished(events: &[WorkflowEvent]) -> (&bool, &String, &Option<UsageSnapshot>) {
        match events
            .iter()
            .find(|event| matches!(event, WorkflowEvent::NodeFinished { .. }))
            .expect("node finished")
        {
            WorkflowEvent::NodeFinished {
                ok, output, usage, ..
            } => (ok, output, usage),
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn empty_final_fails_without_replaying_in_a_fresh_session() {
        let rec = Arc::new(Rec::default());
        let backend = Arc::new(SequenceBackend {
            replies: Mutex::new(std::collections::VecDeque::from(vec![
                done_only(),
                text_done("OK"),
            ])),
            rec: rec.clone(),
        });
        let agent = AgentId::parse("codex").unwrap();
        let registry = Arc::new(SharedBackendRegistry {
            entry: minimal_entry(&agent),
            backend,
            invalidates: AtomicUsize::new(0),
        });

        let events = WorkflowExecutor::new(registry.clone())
            .run(
                one_node_graph(),
                "DIFF".into(),
                "empty-retry".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(!*ok, "accepted empty final must not replay: {output}");
        assert!(output.contains("EmptyFinal"), "{output}");
        let sessions = rec.prompt_sessions.lock().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn empty_final_records_prompt_finish_protocol_diagnostic() {
        let rec = Arc::new(Rec::default());
        let backend = Arc::new(SequenceBackend {
            replies: Mutex::new(std::collections::VecDeque::from(vec![
                done_only(),
                text_done("OK"),
            ])),
            rec,
        });
        let agent = AgentId::parse("codex").unwrap();
        let registry = Arc::new(SharedBackendRegistry {
            entry: minimal_entry(&agent),
            backend,
            invalidates: AtomicUsize::new(0),
        });
        let diagnostic_factory = Arc::new(CapturingDiagnosticFactory::default());

        let events = WorkflowExecutor::new(registry)
            .run_with_diagnostic_context(
                one_node_graph(),
                "DIFF".into(),
                "empty-diagnostic".into(),
                CancellationToken::new(),
                WorkflowDiagnosticContext::new(
                    WorkflowRunContext::default(),
                    diagnostic_factory.clone(),
                ),
            )
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok));

        let diagnostics = diagnostic_factory.events();
        let event = diagnostics
            .iter()
            .find(|event| {
                event.transition().phase() == DiagnosticPhase::PromptFinish
                    && event.transition().status() == PhaseStatus::Failed
            })
            .expect("empty final should emit a PromptFinish failure diagnostic");
        let failure = event.failure().expect("failed event carries diagnostic");
        assert_eq!(failure.failed_phase(), DiagnosticPhase::PromptFinish);
        assert_eq!(failure.code().as_str(), "workflow.empty_final");
        assert_eq!(failure.class(), DiagnosticFailureClass::Protocol);
        assert!(
            failure
                .summary()
                .contains("completed with an empty final agent message"),
            "{}",
            failure.summary()
        );
    }

    #[tokio::test]
    async fn empty_final_is_permanent_even_with_configured_retry() {
        let rec = Arc::new(Rec::default());
        let backend = Arc::new(SequenceBackend {
            replies: Mutex::new(std::collections::VecDeque::from(vec![
                done_only(),
                text_done("WOULD-RECOVER"),
            ])),
            rec: rec.clone(),
        });
        let agent = AgentId::parse("codex").unwrap();
        let registry = Arc::new(SharedBackendRegistry {
            entry: minimal_entry(&agent),
            backend,
            invalidates: AtomicUsize::new(0),
        });

        let events = WorkflowExecutor::new(registry.clone())
            .run(
                retry_graph(Some(retry_policy(2, 0))),
                "DIFF".into(),
                "configured-retry-empty".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(!*ok);
        assert!(output.contains("EmptyFinal"), "{output}");
        assert_eq!(rec.prompt_sessions.lock().unwrap().len(), 1);
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dropped_stream_is_agent_crash_failure() {
        let rec = Arc::new(Rec::default());
        let backend = Arc::new(SequenceBackend {
            replies: Mutex::new(std::collections::VecDeque::from(vec![Vec::<
                Result<Update, BridgeError>,
            >::new()])),
            rec,
        });
        let agent = AgentId::parse("codex").unwrap();
        let registry = Arc::new(SharedBackendRegistry {
            entry: minimal_entry(&agent),
            backend,
            invalidates: AtomicUsize::new(0),
        });

        let events = WorkflowExecutor::new(registry)
            .run(
                one_node_graph(),
                "DIFF".into(),
                "dropped-stream".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(!*ok);
        assert!(
            output.contains("backend stream ended before terminal Done"),
            "{output}"
        );
    }

    #[derive(Default)]
    struct PreflightRec {
        dispatches: Mutex<Vec<(String, String, EffectiveConfig)>>,
        session_configs: Mutex<HashMap<String, EffectiveConfig>>,
        prompts: Mutex<Vec<String>>,
        configured_models: Mutex<Vec<Option<String>>>,
        session_models: Mutex<HashMap<String, Option<String>>>,
    }

    struct PreflightConfigureGate {
        paused_first: AtomicBool,
        entered: tokio::sync::Barrier,
        release: tokio::sync::Notify,
    }

    impl PreflightConfigureGate {
        fn new() -> Self {
            Self {
                paused_first: AtomicBool::new(false),
                entered: tokio::sync::Barrier::new(2),
                release: tokio::sync::Notify::new(),
            }
        }
    }

    struct PreflightBackend {
        rec: Arc<PreflightRec>,
        pong_models: Vec<String>,
        configure_gate: Option<Arc<PreflightConfigureGate>>,
    }

    #[derive(Clone, Copy, Debug)]
    enum PreflightFault {
        Configure,
        PromptAccepted,
        PromptRejected,
        StreamError,
        StreamEof,
        TerminalEmpty,
        TerminalUnexpected,
        TerminalCancelled,
    }

    #[derive(Default)]
    struct PreflightFaultState {
        configures: AtomicUsize,
        prompts: AtomicUsize,
        cancels: AtomicUsize,
        forgets: AtomicUsize,
        session_models: Mutex<HashMap<String, Option<String>>>,
    }

    struct PreflightFaultBackend {
        fault: PreflightFault,
        state: Arc<PreflightFaultState>,
        cleanup_result: Result<BackendCleanupDispositionV1, BridgeError>,
    }

    fn preflight_prompt_failure(accepted: bool) -> BridgeError {
        BridgeError::agent_failure(
            FailureDiagnostic::build_static_code(
                FailureDiagnosticInput {
                    failed_phase: DiagnosticPhase::PromptStart,
                    last_completed_phase: Some(DiagnosticPhase::ConfigApply),
                    class: DiagnosticFailureClass::Transport,
                    disposition: FailureDisposition::Fatal,
                    code: String::new(),
                    summary: "scripted prompt-open failure".to_string(),
                    causes: Vec::new(),
                    stderr_observed: false,
                    stderr_line_count: 0,
                    stderr_scope: None,
                    stderr_tail: None,
                    stderr_redaction: None,
                    retry_after_ms: None,
                    reset_at_ms: None,
                    prompt_may_have_been_accepted: accepted,
                },
                "test.preflight.prompt_open",
                &DiagnosticRedactor::default(),
            )
            .unwrap(),
        )
    }

    #[async_trait::async_trait]
    impl AgentBackend for PreflightFaultBackend {
        async fn prompt(
            &self,
            session: &SessionId,
            parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.state.prompts.fetch_add(1, Ordering::SeqCst);
            let prompt = parts
                .first()
                .map(|part| part.text.as_str())
                .unwrap_or_default();
            let model = self
                .state
                .session_models
                .lock()
                .unwrap()
                .get(session.as_str())
                .cloned()
                .flatten();
            if prompt != WORKFLOW_PREFLIGHT_PROMPT || model.as_deref() == Some("good") {
                return Ok(Box::pin(tokio_stream::iter(text_done("PONG"))));
            }
            match self.fault {
                PreflightFault::Configure => Ok(Box::pin(tokio_stream::iter(text_done("PONG")))),
                PreflightFault::PromptAccepted => Err(preflight_prompt_failure(true)),
                PreflightFault::PromptRejected => Err(preflight_prompt_failure(false)),
                PreflightFault::StreamError => Ok(Box::pin(tokio_stream::iter(vec![Err(
                    BridgeError::agent_crashed("scripted preflight stream failure"),
                )]))),
                PreflightFault::StreamEof => Ok(Box::pin(tokio_stream::empty())),
                PreflightFault::TerminalEmpty => Ok(Box::pin(tokio_stream::iter(done_only()))),
                PreflightFault::TerminalUnexpected => {
                    Ok(Box::pin(tokio_stream::iter(text_done("NOPE"))))
                }
                PreflightFault::TerminalCancelled => {
                    Ok(Box::pin(tokio_stream::iter(vec![Ok(Update::Done {
                        stop_reason: STOP_REASON_CANCELLED.to_string(),
                        prefix_attestation: Default::default(),
                    })])))
                }
            }
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            self.state.cancels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn configure_session(
            &self,
            session: &SessionId,
            spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            self.state.configures.fetch_add(1, Ordering::SeqCst);
            self.state
                .session_models
                .lock()
                .unwrap()
                .insert(session.as_str().to_string(), spec.config.model.clone());
            if matches!(self.fault, PreflightFault::Configure)
                && spec.config.model.as_deref() == Some("bad")
            {
                Err(BridgeError::AgentTimedOut)
            } else {
                Ok(())
            }
        }

        async fn forget_session_observed(
            &self,
            _session: &SessionId,
            _observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<BackendCleanupDispositionV1, BridgeError> {
            self.state.forgets.fetch_add(1, Ordering::SeqCst);
            self.cleanup_result.clone()
        }
    }

    #[async_trait::async_trait]
    impl AgentBackend for PreflightBackend {
        async fn prompt(
            &self,
            session: &SessionId,
            parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let prompt = parts
                .first()
                .map(|part| part.text.clone())
                .unwrap_or_default();
            self.rec.prompts.lock().unwrap().push(prompt.clone());
            let model = self
                .rec
                .session_models
                .lock()
                .unwrap()
                .get(session.as_str())
                .cloned()
                .unwrap_or_default();
            let config = self
                .rec
                .session_configs
                .lock()
                .unwrap()
                .get(session.as_str())
                .cloned()
                .unwrap_or_default();
            self.rec.dispatches.lock().unwrap().push((
                session.as_str().into(),
                prompt.clone(),
                config,
            ));
            tokio::task::yield_now().await;
            if prompt == WORKFLOW_PREFLIGHT_PROMPT {
                if model.as_deref() == Some("reject") {
                    Err(preflight_prompt_failure(false))
                } else if model
                    .as_deref()
                    .is_some_and(|model| self.pong_models.iter().any(|allowed| allowed == model))
                {
                    Ok(Box::pin(tokio_stream::iter(text_done("PONG"))))
                } else {
                    Ok(Box::pin(tokio_stream::iter(done_only())))
                }
            } else {
                Ok(Box::pin(tokio_stream::iter(text_done("REAL"))))
            }
        }

        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn configure_session(
            &self,
            session: &SessionId,
            spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            if let Some(gate) = &self.configure_gate {
                if session.as_str().starts_with("workflow-preflight-")
                    && !gate.paused_first.swap(true, Ordering::SeqCst)
                {
                    gate.entered.wait().await;
                    gate.release.notified().await;
                }
            }
            self.rec
                .session_configs
                .lock()
                .unwrap()
                .insert(session.as_str().into(), spec.config.clone());
            self.rec
                .configured_models
                .lock()
                .unwrap()
                .push(spec.config.model.clone());
            self.rec
                .session_models
                .lock()
                .unwrap()
                .insert(session.as_str().to_string(), spec.config.model.clone());
            Ok(())
        }
    }

    struct SelectionDispatcher {
        backend: Arc<PreflightBackend>,
        entry: AgentEntry,
    }
    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for SelectionDispatcher {
        async fn checkout(
            &self,
            _: &str,
            _: &WorkflowNode,
            _: &str,
            _: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            unreachable!()
        }
        async fn checkout_observed_with_overrides(
            &self,
            _: &str,
            node: &WorkflowNode,
            _: &str,
            _: &WorkflowRunContext,
            overrides: Option<AgentOverride>,
            _: Arc<dyn DiagnosticObserver>,
        ) -> Result<NodeTurn, BridgeError> {
            let session = SessionId::parse(format!("selection-{}", node.id.as_str()))?;
            self.backend
                .configure_session(
                    &session,
                    &SessionSpec::from_config(bridge_core::domain::effective_config(
                        &self.entry,
                        overrides.as_ref(),
                    )),
                )
                .await?;
            Ok(NodeTurn {
                selection: None,
                backend: self.backend.clone(),
                session,
                seed: None,
                cleanup: Box::new(CompositePathCleanup),
            })
        }
    }

    #[tokio::test]
    async fn node_selections_reach_cold_and_dispatcher_with_distinct_preflights() {
        for (preflight, rejection) in [(true, false), (false, false), (true, true)] {
            for warm in [false, true] {
                let rec = Arc::new(PreflightRec::default());
                let models = ["opencode-go/kimi-k3", "opencode-go/deepseek-v4-pro"];
                let backend = Arc::new(PreflightBackend {
                    rec: rec.clone(),
                    pong_models: models
                        .iter()
                        .filter(|s| !rejection || **s != models[1])
                        .map(|s| s.to_string())
                        .collect(),
                    configure_gate: None,
                });
                let mut entry = preflight_entry("default-model", &[]);
                entry.preflight = preflight;
                entry.effort = Some(bridge_core::domain::Effort::Low);
                entry.mode = Some("default-mode".into());
                let registry = Arc::new(SharedBackendRegistry {
                    entry: entry.clone(),
                    backend: backend.clone(),
                    invalidates: AtomicUsize::new(0),
                });
                let executor = WorkflowExecutor::new(registry);
                let mut graph = (*one_node_graph()).clone();
                let mut a = graph.nodes[0].clone();
                a.model = Some(models[0].into());
                a.effort = Some(bridge_core::domain::Effort::High);
                a.mode = Some("code".into());
                let mut b = a.clone();
                b.id = NodeId::parse("b").unwrap();
                b.inputs = vec![];
                b.model = Some(models[1].into());
                let mut c = a.clone();
                c.id = NodeId::parse("c").unwrap();
                c.inputs = vec![a.id.clone(), b.id.clone()];
                let mut d = c.clone();
                d.id = NodeId::parse("d").unwrap();
                d.inputs = vec![c.id.clone()];
                d.effort = None;
                d.mode = None;
                let mut e = d.clone();
                e.id = NodeId::parse("e").unwrap();
                e.inputs = vec![d.id.clone()];
                e.mode = Some("code".into());
                let expected: Vec<_> = [&a, &b, &c, &d, &e]
                    .iter()
                    .map(|n| n.effective_config(&entry))
                    .collect();
                graph.nodes = vec![a, b, c, d, e];
                for node in &mut graph.nodes {
                    node.prompt_template = node.id.as_str().into();
                }
                let stream = if warm {
                    executor.run_with_context_and_dispatcher(
                        Arc::new(graph),
                        "DIFF".into(),
                        "selection-run".into(),
                        CancellationToken::new(),
                        WorkflowRunContext::default(),
                        Arc::new(SelectionDispatcher { backend, entry }),
                    )
                } else {
                    executor.run(
                        Arc::new(graph),
                        "DIFF".into(),
                        "selection-run".into(),
                        CancellationToken::new(),
                    )
                };
                let events: Vec<_> = stream
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .map(Result::unwrap)
                    .collect();
                let starts: Vec<_> = events
                    .iter()
                    .filter_map(|e| match e {
                        WorkflowEvent::NodeStarted { selection, .. } => selection.clone(),
                        _ => None,
                    })
                    .collect();
                assert_eq!(starts, expected, "warm={warm}, preflight={preflight}");
                assert!(events.iter().any(|e| matches!(
                    e,
                    WorkflowEvent::Terminal {
                        outcome: WorkflowOutcome::Completed,
                        ..
                    }
                )));
                assert!(events.iter().any(|e| matches!(e, WorkflowEvent::NodeFinished { node, ok, .. } if node.as_str() == "b" && *ok != rejection)));
                let dispatches = rec.dispatches.lock().unwrap();
                for (node, selection) in ["only", "b", "c", "d", "e"].into_iter().zip(&expected) {
                    let actual: Vec<_> = dispatches
                        .iter()
                        .filter(|(_, prompt, _)| prompt == node)
                        .collect();
                    assert_eq!(actual.len(), usize::from(!(rejection && node == "b")));
                    for (_, _, config) in actual {
                        assert_eq!(config, selection, "real prompt for {node}");
                    }
                }
                let probes = rec
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|s| s.as_str() == WORKFLOW_PREFLIGHT_PROMPT)
                    .count();
                let probe_sessions: std::collections::HashSet<_> = dispatches
                    .iter()
                    .filter(|(_, prompt, _)| prompt == WORKFLOW_PREFLIGHT_PROMPT)
                    .map(|(session, _, _)| session)
                    .collect();
                assert_eq!(
                    probe_sessions.len(),
                    probes,
                    "distinct probes must not share a session"
                );
                assert_eq!(
                    probes,
                    if preflight { 4 } else { 0 },
                    "distinct selections probe separately and identical selections reuse"
                );
            }
        }
    }

    #[test]
    fn workflow_preflight_pong_match_is_byte_exact() {
        assert!(is_exact_preflight_pong("PONG"));
        for response in [" PONG", "PONG ", "\nPONG", "PONG\n", "pong"] {
            assert!(
                !is_exact_preflight_pong(response),
                "preflight accepted non-exact response {response:?}"
            );
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PreflightCancelPhase {
        Resolve,
        Configure,
        PromptOpen,
    }

    struct PreflightCancelGate {
        phase: PreflightCancelPhase,
        entered: tokio::sync::Barrier,
        release: tokio::sync::Notify,
    }

    impl PreflightCancelGate {
        fn new(phase: PreflightCancelPhase) -> Self {
            Self {
                phase,
                entered: tokio::sync::Barrier::new(2),
                release: tokio::sync::Notify::new(),
            }
        }

        async fn pause(&self, phase: PreflightCancelPhase) {
            if self.phase == phase {
                self.entered.wait().await;
                self.release.notified().await;
            }
        }
    }

    #[derive(Default)]
    struct PreflightCancelState {
        resolves: AtomicUsize,
        configures: AtomicUsize,
        prompts: AtomicUsize,
        cancels: AtomicUsize,
        forgets: AtomicUsize,
    }

    struct CancelPreflightBackend {
        gate: Arc<PreflightCancelGate>,
        state: Arc<PreflightCancelState>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for CancelPreflightBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.state.prompts.fetch_add(1, Ordering::SeqCst);
            self.gate.pause(PreflightCancelPhase::PromptOpen).await;
            Ok(Box::pin(tokio_stream::iter(text_done("PONG"))))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            self.state.cancels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn configure_session(
            &self,
            _session: &SessionId,
            _spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            self.state.configures.fetch_add(1, Ordering::SeqCst);
            self.gate.pause(PreflightCancelPhase::Configure).await;
            Ok(())
        }

        async fn forget_session(&self, _session: &SessionId) {
            self.state.forgets.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct CancelPreflightRegistry {
        entry: AgentEntry,
        backend: Arc<dyn AgentBackend>,
        gate: Arc<PreflightCancelGate>,
        state: Arc<PreflightCancelState>,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for CancelPreflightRegistry {
        async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
            let ordinal = self.state.resolves.fetch_add(1, Ordering::SeqCst) + 1;
            if ordinal == 2 {
                self.gate.pause(PreflightCancelPhase::Resolve).await;
            }
            Ok(Resolved {
                entry: Arc::new(self.entry.clone()),
                backend: self.backend.clone(),
                lease: Box::new(NoopLease),
            })
        }

        fn default_id(&self) -> AgentId {
            self.entry.id.clone()
        }

        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        fn entry_snapshot(&self, _id: &AgentId) -> Option<Arc<AgentEntry>> {
            Some(Arc::new(self.entry.clone()))
        }

        fn list(&self) -> Vec<AgentId> {
            vec![self.entry.id.clone()]
        }
    }

    async fn run_canceled_preflight(phase: PreflightCancelPhase) -> Arc<PreflightCancelState> {
        let gate = Arc::new(PreflightCancelGate::new(phase));
        let state = Arc::new(PreflightCancelState::default());
        let backend: Arc<dyn AgentBackend> = Arc::new(CancelPreflightBackend {
            gate: gate.clone(),
            state: state.clone(),
        });
        let registry = Arc::new(CancelPreflightRegistry {
            entry: preflight_entry("good", &[]),
            backend,
            gate: gate.clone(),
            state: state.clone(),
        });
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            WorkflowExecutor::new(registry)
                .run(
                    one_node_graph(),
                    "DIFF".into(),
                    format!("preflight-cancel-{phase:?}"),
                    task_cancel,
                )
                .collect::<Vec<_>>()
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), gate.entered.wait())
            .await
            .expect("preflight phase should reach the gate");
        cancel.cancel();
        let events = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("canceled preflight should settle")
            .expect("preflight task should join")
            .into_iter()
            .map(|event| event.expect("workflow event"))
            .collect::<Vec<_>>();
        let (ok, output, _) = node_finished(&events);
        assert!(!*ok, "canceled preflight cannot succeed: {output}");
        assert!(output.contains("canceled"), "{output}");
        state
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn preflight_cancel_during_resolve_settles_without_prompt() {
        let state = run_canceled_preflight(PreflightCancelPhase::Resolve).await;
        assert_eq!(state.resolves.load(Ordering::SeqCst), 2);
        assert_eq!(state.configures.load(Ordering::SeqCst), 0);
        assert_eq!(state.prompts.load(Ordering::SeqCst), 0);
        assert_eq!(state.cancels.load(Ordering::SeqCst), 0);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn preflight_cancel_during_configure_forgets_without_prompt() {
        let state = run_canceled_preflight(PreflightCancelPhase::Configure).await;
        assert_eq!(state.resolves.load(Ordering::SeqCst), 2);
        assert_eq!(state.configures.load(Ordering::SeqCst), 1);
        assert_eq!(state.prompts.load(Ordering::SeqCst), 0);
        assert_eq!(state.cancels.load(Ordering::SeqCst), 0);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn preflight_cancel_during_prompt_open_cancels_and_forgets() {
        let state = run_canceled_preflight(PreflightCancelPhase::PromptOpen).await;
        assert_eq!(state.resolves.load(Ordering::SeqCst), 2);
        assert_eq!(state.configures.load(Ordering::SeqCst), 1);
        assert_eq!(state.prompts.load(Ordering::SeqCst), 1);
        assert_eq!(state.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 1);
    }

    #[derive(Default)]
    struct ProgressRichSink {
        progress: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl bridge_core::ports::RichEventSink for ProgressRichSink {
        fn record(&self, kind: bridge_core::orch::OrchEventKind) {
            if let bridge_core::orch::OrchEventKind::Progress { progress } = kind {
                self.progress
                    .lock()
                    .unwrap()
                    .push(progress.text().to_string());
            }
        }

        async fn flush(&self) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct ProgressRichFactory {
        sink: Arc<ProgressRichSink>,
    }

    impl RichEventSinkFactory for ProgressRichFactory {
        fn make(&self, _node: &NodeId) -> Arc<dyn bridge_core::ports::RichEventSink> {
            self.sink.clone()
        }
    }

    struct PreflightDispatcher {
        backend: Arc<PreflightBackend>,
        checkout_models: Mutex<Vec<Option<String>>>,
    }

    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for PreflightDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            panic!("preflight dispatcher test must use observed override checkout")
        }

        async fn checkout_observed_with_overrides(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
            overrides: Option<AgentOverride>,
            _observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<NodeTurn, BridgeError> {
            self.checkout_models
                .lock()
                .unwrap()
                .push(overrides.and_then(|override_config| override_config.model));
            Ok(NodeTurn {
                selection: None,
                backend: self.backend.clone(),
                session: SessionId::parse("workflow-preflight-dispatcher").unwrap(),
                seed: None,
                cleanup: Box::new(CompositePathCleanup),
            })
        }
    }

    fn preflight_dispatcher(backend: Arc<PreflightBackend>) -> Arc<PreflightDispatcher> {
        Arc::new(PreflightDispatcher {
            backend,
            checkout_models: Mutex::new(Vec::new()),
        })
    }

    fn preflight_entry(base: &str, fallbacks: &[&str]) -> bridge_core::domain::AgentEntry {
        let agent = AgentId::parse("codex").unwrap();
        let mut entry = minimal_entry(&agent);
        entry.model = Some(base.to_string());
        entry.preflight = true;
        entry.fallback_models = fallbacks.iter().map(|model| model.to_string()).collect();
        entry
    }

    /// Records the liveness request of every turn it is configured for.
    #[derive(Default)]
    struct LivenessRecordingBackend {
        turns: Mutex<Vec<bridge_core::turn_liveness::TurnLivenessRequestV1>>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for LivenessRecordingBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            Ok(Box::pin(tokio_stream::iter(text_done("PONG"))))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn configure_turn(&self, _session: &SessionId, meta: TurnMeta) {
            self.turns.lock().unwrap().push(meta.liveness);
        }
    }

    struct LivenessPreflightRegistry {
        entry: AgentEntry,
        backend: Arc<dyn AgentBackend>,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for LivenessPreflightRegistry {
        async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
            Ok(Resolved {
                entry: Arc::new(self.entry.clone()),
                backend: self.backend.clone(),
                lease: Box::new(NoopLease),
            })
        }

        fn default_id(&self) -> AgentId {
            self.entry.id.clone()
        }

        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        fn entry_snapshot(&self, _id: &AgentId) -> Option<Arc<AgentEntry>> {
            Some(Arc::new(self.entry.clone()))
        }

        fn list(&self) -> Vec<AgentId> {
            vec![self.entry.id.clone()]
        }
    }

    struct LivenessWarmDispatcher {
        backend: Arc<dyn AgentBackend>,
    }

    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for LivenessWarmDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            Ok(NodeTurn {
                selection: None,
                backend: self.backend.clone(),
                session: SessionId::parse("workflow-liveness-warm").unwrap(),
                seed: None,
                cleanup: Box::new(CompositePathCleanup),
            })
        }
    }

    /// I1 test 19 (workflow half): a workflow turn with no frozen controls (preflight, warm and
    /// cold on the unbound route) requests silence and work cutoff off, so such a node silent
    /// past 31 minutes, or past two hours, is not cut by the turn engine. The backend half
    /// (`a_turn_requesting_silence_and_work_off_runs_unbounded`) runs such a turn through
    /// `AcpBackend`; bound turns are covered by the I2a tests in
    /// `tests/r2f1a_bound_executor.rs`.
    #[tokio::test]
    async fn unbound_workflow_turn_sites_request_silence_and_work_cutoff_off() {
        use bridge_core::turn_liveness::{
            resolve_turn_liveness_v1, TurnLivenessRequestV1, TurnLivenessTracker,
            TurnLivenessValueV1,
        };
        let interim = TurnLivenessRequestV1 {
            silence: TurnLivenessValueV1::Off,
            work_cutoff: TurnLivenessValueV1::Off,
            client_watching: false,
            observer_key: None,
        };
        let entry = preflight_entry("good", &[]);

        let cold = Arc::new(LivenessRecordingBackend::default());
        let events = WorkflowExecutor::new(Arc::new(LivenessPreflightRegistry {
            entry: entry.clone(),
            backend: cold.clone(),
        }))
        .run(
            one_node_graph(),
            "DIFF".into(),
            "liveness-cold".into(),
            CancellationToken::new(),
        )
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|event| event.expect("workflow event"))
        .collect::<Vec<_>>();
        assert!(*node_finished(&events).0, "the cold node completes");

        let warm = Arc::new(LivenessRecordingBackend::default());
        let events = WorkflowExecutor::new(Arc::new(LivenessPreflightRegistry {
            entry: entry.clone(),
            backend: warm.clone(),
        }))
        .run_with_context_and_dispatcher(
            one_node_graph(),
            "DIFF".into(),
            "liveness-warm".into(),
            CancellationToken::new(),
            WorkflowRunContext::default(),
            Arc::new(LivenessWarmDispatcher {
                backend: warm.clone(),
            }),
        )
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|event| event.expect("workflow event"))
        .collect::<Vec<_>>();
        assert!(*node_finished(&events).0, "the warm node completes");

        // One preflight turn and one node turn on each path.
        for turns in [&cold.turns, &warm.turns] {
            let turns = turns.lock().unwrap().clone();
            assert_eq!(turns, vec![interim.clone(), interim.clone()]);
            for request in turns {
                let tracker = TurnLivenessTracker::new(resolve_turn_liveness_v1(
                    &request,
                    entry.liveness.as_ref(),
                ));
                assert_eq!(tracker.due_cause(31 * 60_000, false), None);
                assert_eq!(tracker.due_cause(3 * 60 * 60_000, false), None);
            }
        }
    }

    /// I3: every workflow turn site (preflight, cold and warm node) registers its turn under
    /// the run's observer key, and a run without one registers nothing. The key never makes a
    /// workflow turn watched.
    #[tokio::test]
    async fn every_workflow_turn_site_carries_the_run_observer_key() {
        let entry = preflight_entry("good", &[]);
        let observed = || WorkflowRunContext {
            observer_key: Some("exec-observed".into()),
            ..WorkflowRunContext::default()
        };

        let cold = Arc::new(LivenessRecordingBackend::default());
        let events = WorkflowExecutor::new(Arc::new(LivenessPreflightRegistry {
            entry: entry.clone(),
            backend: cold.clone(),
        }))
        .run_with_context(
            one_node_graph(),
            "DIFF".into(),
            "attempt-observed-cold".into(),
            CancellationToken::new(),
            observed(),
        )
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|event| event.expect("workflow event"))
        .collect::<Vec<_>>();
        assert!(*node_finished(&events).0, "the cold node completes");

        let warm = Arc::new(LivenessRecordingBackend::default());
        let events = WorkflowExecutor::new(Arc::new(LivenessPreflightRegistry {
            entry: entry.clone(),
            backend: warm.clone(),
        }))
        .run_with_context_and_dispatcher(
            one_node_graph(),
            "DIFF".into(),
            "attempt-observed-warm".into(),
            CancellationToken::new(),
            observed(),
            Arc::new(LivenessWarmDispatcher {
                backend: warm.clone(),
            }),
        )
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(|event| event.expect("workflow event"))
        .collect::<Vec<_>>();
        assert!(*node_finished(&events).0, "the warm node completes");

        for turns in [&cold.turns, &warm.turns] {
            let turns = turns.lock().unwrap().clone();
            assert_eq!(turns.len(), 2, "one preflight turn and one node turn");
            for request in turns {
                assert_eq!(request.observer_key.as_deref(), Some("exec-observed"));
                assert!(!request.client_watching);
            }
        }
    }

    /// I2a: the frozen silence cutoff maps onto the turn request (`None` → off, `AgentDefault` →
    /// inherit, `Activity` → that duration); the turn work cutoff stays off whatever it is.
    #[test]
    fn workflow_turn_liveness_maps_the_frozen_silence_cutoff() {
        use bridge_core::execution_policy::SilenceCutoffV1;

        let mut controls = resolve_execution_policy_v1(
            &WorkflowControlDefaultsV1::default(),
            &ExecutionPolicyInvocationV1::default(),
            false,
            PolicyActivationV1::Production,
        )
        .unwrap();
        assert_eq!(
            controls.profile.silence_cutoff,
            SilenceCutoffV1::AgentDefault
        );
        for (frozen, expected) in [
            (SilenceCutoffV1::None, TurnLivenessValueV1::Off),
            (SilenceCutoffV1::AgentDefault, TurnLivenessValueV1::Inherit),
            (
                SilenceCutoffV1::Activity {
                    silence_ms: 600_000,
                },
                TurnLivenessValueV1::Ms(600_000),
            ),
        ] {
            controls.profile.silence_cutoff = frozen;
            assert_eq!(
                workflow_turn_liveness_v1(Some(&controls)),
                TurnLivenessRequestV1 {
                    silence: expected,
                    work_cutoff: TurnLivenessValueV1::Off,
                    client_watching: false,
                    observer_key: None,
                },
                "{frozen:?}"
            );
        }
        assert_eq!(
            workflow_turn_liveness_v1(None).silence,
            TurnLivenessValueV1::Off,
            "a turn with no frozen controls keeps no silence cutoff"
        );
    }

    async fn exercise_preflight_fault(
        fault: PreflightFault,
    ) -> (
        Result<PreflightDecision, PreflightFailure>,
        Result<PreflightDecision, PreflightFailure>,
        Arc<PreflightFaultState>,
        Arc<SharedBackendRegistry>,
    ) {
        exercise_preflight_fault_with_cleanup(fault, Ok(BackendCleanupDispositionV1::Complete))
            .await
    }

    async fn exercise_preflight_fault_with_cleanup(
        fault: PreflightFault,
        cleanup_result: Result<BackendCleanupDispositionV1, BridgeError>,
    ) -> (
        Result<PreflightDecision, PreflightFailure>,
        Result<PreflightDecision, PreflightFailure>,
        Arc<PreflightFaultState>,
        Arc<SharedBackendRegistry>,
    ) {
        let state = Arc::new(PreflightFaultState::default());
        let backend: Arc<dyn AgentBackend> = Arc::new(PreflightFaultBackend {
            fault,
            state: state.clone(),
            cleanup_result,
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("bad", &["good"]),
            backend,
            invalidates: AtomicUsize::new(0),
        });
        let executor = WorkflowExecutor::new(registry.clone());
        let graph = one_node_graph();
        let node = graph.nodes[0].clone();
        let diagnostic_factory: Arc<dyn DiagnosticObserverFactory> =
            Arc::new(RecordingDiagnosticFactory::default());
        let cancel = CancellationToken::new();
        let ctx = WorkflowRunContext::default();
        let cache: PreflightCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let cleanup_tracker = WorkflowCleanupTracker::default();
        let prompt_dispatch = None;

        let first = executor
            .ensure_agent_preflight(
                "w",
                &node,
                "preflight-fault",
                &ctx,
                &diagnostic_factory,
                &prompt_dispatch,
                &cancel,
                Arc::new(registry.entry.clone()),
                &cache,
                &cleanup_tracker,
            )
            .await;
        let second = executor
            .ensure_agent_preflight(
                "w",
                &node,
                "preflight-fault",
                &ctx,
                &diagnostic_factory,
                &prompt_dispatch,
                &cancel,
                Arc::new(registry.entry.clone()),
                &cache,
                &cleanup_tracker,
            )
            .await;
        (first, second, state, registry)
    }

    #[tokio::test]
    async fn preflight_metadata_failure_cannot_leave_configured_state_behind() {
        let state = Arc::new(PreflightFaultState::default());
        let backend: Arc<dyn AgentBackend> = Arc::new(PreflightFaultBackend {
            fault: PreflightFault::PromptAccepted,
            state: state.clone(),
            cleanup_result: Ok(BackendCleanupDispositionV1::Complete),
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("good", &[]),
            backend,
            invalidates: AtomicUsize::new(0),
        });
        let executor = WorkflowExecutor::new(registry.clone());
        let graph = one_node_graph();
        let node = graph.nodes[0].clone();
        let diagnostic_factory: Arc<dyn DiagnosticObserverFactory> =
            Arc::new(RecordingDiagnosticFactory::default());
        let cancel = CancellationToken::new();
        let ctx = WorkflowRunContext::default();
        let cache: PreflightCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let cleanup_tracker = WorkflowCleanupTracker::default();
        let prompt_dispatch = None;

        executor
            .preflight_metadata_fault
            .store(true, Ordering::SeqCst);
        let first = executor
            .ensure_agent_preflight(
                "w",
                &node,
                "preflight-metadata-fault",
                &ctx,
                &diagnostic_factory,
                &prompt_dispatch,
                &cancel,
                Arc::new(registry.entry.clone()),
                &cache,
                &cleanup_tracker,
            )
            .await;
        let failure = first.expect_err("the injected metadata fault must fail preflight");
        assert!(
            matches!(&failure, PreflightFailure::Hard { message, .. }
                if message.contains("injected preflight metadata fault")),
            "unexpected failure: {failure:?}"
        );
        // Fallible turn metadata must be constructed before ANY backend
        // effect: a metadata failure performs zero configurations, so the
        // evicted (pre-effect, proven-clean) cell cannot leave configured
        // session state behind for a later node to reuse.
        assert_eq!(
            state.configures.load(Ordering::SeqCst),
            0,
            "a metadata failure must not follow a configuration effect"
        );
        assert_eq!(state.prompts.load(Ordering::SeqCst), 0);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn preflight_prompt_open_after_possible_acceptance_is_sticky_and_never_falls_back() {
        let (first, second, state, registry) =
            exercise_preflight_fault(PreflightFault::PromptAccepted).await;
        assert!(matches!(first, Err(PreflightFailure::Hard { .. })));
        assert!(matches!(second, Err(PreflightFailure::Hard { .. })));
        assert_eq!(state.prompts.load(Ordering::SeqCst), 1);
        assert_eq!(state.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 1);
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn preflight_stream_error_is_sticky_and_never_falls_back() {
        let (first, second, state, registry) =
            exercise_preflight_fault(PreflightFault::StreamError).await;
        assert!(matches!(first, Err(PreflightFailure::Hard { .. })));
        assert!(matches!(second, Err(PreflightFailure::Hard { .. })));
        assert_eq!(state.prompts.load(Ordering::SeqCst), 1);
        assert_eq!(state.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 1);
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn preflight_missing_terminal_is_sticky_and_never_falls_back() {
        let (first, second, state, registry) =
            exercise_preflight_fault(PreflightFault::StreamEof).await;
        assert!(matches!(first, Err(PreflightFailure::Hard { .. })));
        assert!(matches!(second, Err(PreflightFailure::Hard { .. })));
        assert_eq!(state.prompts.load(Ordering::SeqCst), 1);
        assert_eq!(state.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 1);
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn preflight_terminal_failures_preserve_response_reason_after_complete_cleanup() {
        for (fault, expected_reason) in [
            (PreflightFault::TerminalEmpty, "empty final"),
            (
                PreflightFault::TerminalUnexpected,
                "unexpected smoke response",
            ),
            (
                PreflightFault::TerminalCancelled,
                "preflight canceled by agent",
            ),
        ] {
            let (first, second, state, registry) = exercise_preflight_fault(fault).await;
            let first_message = match &first {
                Err(PreflightFailure::Hard { message, .. }) => message,
                other => {
                    panic!("{fault:?} must fail after the accepted terminal response: {other:?}")
                }
            };
            let second_message = match &second {
                Err(PreflightFailure::Hard { message, .. }) => message,
                other => panic!("{fault:?} must remain sticky within the workflow run: {other:?}"),
            };
            assert!(first_message.contains(expected_reason), "{first_message}");
            assert!(
                !first_message.contains("cleanup incomplete: Complete"),
                "{first_message}"
            );
            assert_eq!(second_message, first_message, "{fault:?}");
            assert_eq!(state.prompts.load(Ordering::SeqCst), 1, "{fault:?}");
            assert_eq!(state.cancels.load(Ordering::SeqCst), 0, "{fault:?}");
            assert_eq!(state.forgets.load(Ordering::SeqCst), 1, "{fault:?}");
            assert_eq!(registry.invalidates.load(Ordering::SeqCst), 0, "{fault:?}");
        }
    }

    #[tokio::test]
    async fn preflight_unproven_cleanup_is_sticky_after_pre_acceptance_failure() {
        let mut redispatches = Vec::new();
        for fault in [PreflightFault::Configure, PreflightFault::PromptRejected] {
            for cleanup_result in [
                Ok(BackendCleanupDispositionV1::Unknown),
                Ok(BackendCleanupDispositionV1::Retained),
                Ok(BackendCleanupDispositionV1::Preserved),
                Err(BridgeError::AgentTimedOut),
            ] {
                let cleanup_label = format!("{cleanup_result:?}");
                let (first, second, state, registry) =
                    exercise_preflight_fault_with_cleanup(fault, cleanup_result).await;
                assert!(
                    matches!(first, Err(PreflightFailure::Hard { .. })),
                    "{fault:?}"
                );
                assert!(
                    matches!(second, Err(PreflightFailure::Hard { .. })),
                    "{fault:?}"
                );
                let actual = (
                    state.configures.load(Ordering::SeqCst),
                    state.prompts.load(Ordering::SeqCst),
                    state.cancels.load(Ordering::SeqCst),
                    state.forgets.load(Ordering::SeqCst),
                    registry.invalidates.load(Ordering::SeqCst),
                );
                let expected = (
                    1,
                    usize::from(matches!(fault, PreflightFault::PromptRejected)),
                    0,
                    1,
                    0,
                );
                if actual != expected {
                    redispatches.push(format!("{fault:?}/{cleanup_label}: {actual:?}"));
                }
            }
        }
        assert!(
            redispatches.is_empty(),
            "a second preflight dispatch occurred: {redispatches:#?}"
        );
    }

    #[tokio::test]
    async fn proven_pre_acceptance_prompt_rejection_may_use_fallback() {
        let (first, second, state, registry) =
            exercise_preflight_fault(PreflightFault::PromptRejected).await;
        assert_eq!(first.unwrap().selected_model.as_deref(), Some("good"));
        assert_eq!(second.unwrap().selected_model.as_deref(), Some("good"));
        assert_eq!(state.prompts.load(Ordering::SeqCst), 2);
        assert_eq!(state.cancels.load(Ordering::SeqCst), 0);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 2);
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn preflight_configure_failure_with_complete_cleanup_falls_back_and_caches() {
        let (first, second, state, registry) =
            exercise_preflight_fault(PreflightFault::Configure).await;

        assert_eq!(first.unwrap().selected_model.as_deref(), Some("good"));
        assert_eq!(second.unwrap().selected_model.as_deref(), Some("good"));
        assert_eq!(state.configures.load(Ordering::SeqCst), 2);
        assert_eq!(state.prompts.load(Ordering::SeqCst), 1);
        assert_eq!(state.cancels.load(Ordering::SeqCst), 0);
        assert_eq!(state.forgets.load(Ordering::SeqCst), 2);
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn preflight_proven_rejection_substitutes_fallback_and_records_progress() {
        let rec = Arc::new(PreflightRec::default());
        let backend = Arc::new(PreflightBackend {
            rec: rec.clone(),
            pong_models: vec!["good".into()],
            configure_gate: None,
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("reject", &["good"]),
            backend,
            invalidates: AtomicUsize::new(0),
        });
        let rich = Arc::new(ProgressRichSink::default());
        let ctx = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(ProgressRichFactory { sink: rich.clone() })),
            ..WorkflowRunContext::default()
        };

        let events = WorkflowExecutor::new(registry.clone())
            .run_with_context(
                one_node_graph(),
                "DIFF".into(),
                "preflight-fallback".into(),
                CancellationToken::new(),
                ctx,
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(
            *ok,
            "fallback-selected model should run real turn: {output}"
        );
        assert_eq!(output, "REAL");
        assert_eq!(
            rec.configured_models.lock().unwrap().as_slice(),
            [
                Some("reject".into()),
                Some("good".into()),
                Some("good".into())
            ]
        );
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 1);
        assert!(
            rich.progress
                .lock()
                .unwrap()
                .iter()
                .any(|text| text.contains("reject -> good")),
            "fallback substitution should be recorded"
        );
    }

    #[tokio::test]
    async fn preflight_ladder_stops_after_fallback_accepts_empty_final() {
        let rec = Arc::new(PreflightRec::default());
        let backend = Arc::new(PreflightBackend {
            rec: rec.clone(),
            pong_models: vec![],
            configure_gate: None,
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("reject", &["worse"]),
            backend,
            invalidates: AtomicUsize::new(0),
        });

        let events = WorkflowExecutor::new(registry)
            .run(
                one_node_graph(),
                "DIFF".into(),
                "preflight-exhausted".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(!*ok);
        assert!(output.contains("preflight stopped"), "{output}");
        assert!(output.contains("model=reject"), "{output}");
        assert!(output.contains("model=worse"), "{output}");
        assert_eq!(
            rec.prompts.lock().unwrap().as_slice(),
            [WORKFLOW_PREFLIGHT_PROMPT, WORKFLOW_PREFLIGHT_PROMPT]
        );
    }

    #[tokio::test]
    async fn dispatcher_preflight_runs_before_warm_checkout_when_enabled() {
        let rec = Arc::new(PreflightRec::default());
        let backend = Arc::new(PreflightBackend {
            rec: rec.clone(),
            pong_models: vec!["good".into()],
            configure_gate: None,
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("good", &[]),
            backend: backend.clone(),
            invalidates: AtomicUsize::new(0),
        });
        let dispatcher = preflight_dispatcher(backend);
        let telemetry = Arc::new(
            bridge_core::attempt_activity::AttemptTelemetrySinkFactory::new(
                "dispatcher-preflight-evidence",
            ),
        );

        let events = WorkflowExecutor::new(registry)
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "dispatcher-preflight".into(),
                CancellationToken::new(),
                WorkflowRunContext {
                    make_rich_sink: Some(telemetry.clone()),
                    ..WorkflowRunContext::default()
                },
                dispatcher.clone(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(
            *ok,
            "warm dispatcher real turn should run after preflight: {output}"
        );
        assert_eq!(output, "REAL");
        assert_eq!(
            rec.prompts.lock().unwrap().clone(),
            vec![
                WORKFLOW_PREFLIGHT_PROMPT.to_string(),
                "echo DIFF".to_string()
            ]
        );
        assert_eq!(
            dispatcher.checkout_models.lock().unwrap().clone(),
            vec![None]
        );
        telemetry.evidence().close_all();
        assert_eq!(
            telemetry.evidence().counts().reached,
            2,
            "the genuine preflight and real node prompt are both provider turns"
        );
    }

    #[tokio::test]
    async fn dispatcher_preflight_proven_rejection_substitutes_fallback_and_records_progress() {
        let rec = Arc::new(PreflightRec::default());
        let backend = Arc::new(PreflightBackend {
            rec: rec.clone(),
            pong_models: vec!["good".into()],
            configure_gate: None,
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("reject", &["good"]),
            backend: backend.clone(),
            invalidates: AtomicUsize::new(0),
        });
        let dispatcher = preflight_dispatcher(backend);
        let rich = Arc::new(ProgressRichSink::default());
        let ctx = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(ProgressRichFactory { sink: rich.clone() })),
            ..WorkflowRunContext::default()
        };

        let events = WorkflowExecutor::new(registry.clone())
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "dispatcher-preflight-fallback".into(),
                CancellationToken::new(),
                ctx,
                dispatcher.clone(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(
            *ok,
            "fallback-selected warm model should run real turn: {output}"
        );
        assert_eq!(output, "REAL");
        assert_eq!(
            rec.configured_models.lock().unwrap().as_slice(),
            [Some("reject".into()), Some("good".into())]
        );
        assert_eq!(
            rec.prompts.lock().unwrap().clone(),
            vec![
                WORKFLOW_PREFLIGHT_PROMPT.to_string(),
                WORKFLOW_PREFLIGHT_PROMPT.to_string(),
                "echo DIFF".to_string(),
            ]
        );
        assert_eq!(registry.invalidates.load(Ordering::SeqCst), 1);
        assert_eq!(
            dispatcher.checkout_models.lock().unwrap().clone(),
            vec![Some("good".to_string())]
        );
        assert!(
            rich.progress
                .lock()
                .unwrap()
                .iter()
                .any(|text| text.contains("reject -> good")),
            "fallback substitution should be recorded"
        );
    }

    #[tokio::test]
    async fn dispatcher_preflight_stops_after_fallback_accepts_empty_final() {
        let rec = Arc::new(PreflightRec::default());
        let backend = Arc::new(PreflightBackend {
            rec: rec.clone(),
            pong_models: vec![],
            configure_gate: None,
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("reject", &["worse"]),
            backend: backend.clone(),
            invalidates: AtomicUsize::new(0),
        });
        let dispatcher = preflight_dispatcher(backend);

        let events = WorkflowExecutor::new(registry)
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "dispatcher-preflight-exhausted".into(),
                CancellationToken::new(),
                WorkflowRunContext::default(),
                dispatcher.clone(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(!*ok);
        assert!(output.contains("preflight stopped"), "{output}");
        assert!(output.contains("model=reject"), "{output}");
        assert!(output.contains("model=worse"), "{output}");
        assert_eq!(
            rec.prompts.lock().unwrap().clone(),
            vec![
                WORKFLOW_PREFLIGHT_PROMPT.to_string(),
                WORKFLOW_PREFLIGHT_PROMPT.to_string(),
            ]
        );
        assert_eq!(dispatcher.checkout_models.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn preflight_cache_is_shared_by_inline_and_dispatcher_paths() {
        let rec = Arc::new(PreflightRec::default());
        let backend = Arc::new(PreflightBackend {
            rec: rec.clone(),
            pong_models: vec!["good".into()],
            configure_gate: None,
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("reject", &["good"]),
            backend: backend.clone(),
            invalidates: AtomicUsize::new(0),
        });
        let executor = WorkflowExecutor::new(registry);
        let graph = one_node_graph();
        let node = graph.nodes[0].clone();
        let vars = HashMap::from([("input", "DIFF")]);
        let run_id = "shared-preflight-cache";
        let cancel = CancellationToken::new();
        let ctx = WorkflowRunContext::default();
        let diagnostic_factory: Arc<dyn DiagnosticObserverFactory> =
            Arc::new(RecordingDiagnosticFactory::default());
        let prompt_dispatch = None;
        let cleanup_tracker = WorkflowCleanupTracker::default();
        let preflight_cache: PreflightCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

        let inline_output = executor
            .run_node(
                "w",
                &node,
                &vars,
                run_id,
                &cancel,
                &ctx,
                &diagnostic_factory,
                &prompt_dispatch,
                &cleanup_tracker,
                None,
                &preflight_cache,
                None,
            )
            .await
            .unwrap();
        assert!(
            inline_output.ok,
            "inline path should run after fallback preflight: {}",
            inline_output.text
        );
        assert_eq!(inline_output.text, "REAL");

        let dispatcher = preflight_dispatcher(backend);
        let dispatcher_dyn: Arc<dyn WorkflowNodeDispatcher> = dispatcher.clone();
        let dispatcher_output = executor
            .run_node(
                "w",
                &node,
                &vars,
                run_id,
                &cancel,
                &ctx,
                &diagnostic_factory,
                &prompt_dispatch,
                &cleanup_tracker,
                Some(&dispatcher_dyn),
                &preflight_cache,
                None,
            )
            .await
            .unwrap();
        assert!(
            dispatcher_output.ok,
            "dispatcher path should reuse cached preflight: {}",
            dispatcher_output.text
        );
        assert_eq!(dispatcher_output.text, "REAL");

        let prompts = rec.prompts.lock().unwrap().clone();
        assert_eq!(
            prompts
                .iter()
                .filter(|prompt| prompt.as_str() == WORKFLOW_PREFLIGHT_PROMPT)
                .count(),
            2,
            "dispatcher path must not run a second smoke ladder: {prompts:?}"
        );
        assert_eq!(
            prompts,
            vec![
                WORKFLOW_PREFLIGHT_PROMPT.to_string(),
                WORKFLOW_PREFLIGHT_PROMPT.to_string(),
                "echo DIFF".to_string(),
                "echo DIFF".to_string(),
            ]
        );
        assert_eq!(
            dispatcher.checkout_models.lock().unwrap().clone(),
            vec![Some("good".to_string())],
            "cached fallback decisions must still be forwarded as dispatcher model overrides"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_preflight_first_miss_single_flights_per_agent() {
        let rec = Arc::new(PreflightRec::default());
        let gate = Arc::new(PreflightConfigureGate::new());
        let backend = Arc::new(PreflightBackend {
            rec: rec.clone(),
            pong_models: vec!["good".into()],
            configure_gate: Some(gate.clone()),
        });
        let registry = Arc::new(SharedBackendRegistry {
            entry: preflight_entry("reject", &["good"]),
            backend,
            invalidates: AtomicUsize::new(0),
        });
        let executor = Arc::new(WorkflowExecutor::new(registry.clone()));
        let graph = one_node_graph();
        let node = graph.nodes[0].clone();
        let diagnostic_factory: Arc<dyn DiagnosticObserverFactory> =
            Arc::new(RecordingDiagnosticFactory::default());
        let prompt_dispatch = None;
        let cleanup_tracker = Arc::new(WorkflowCleanupTracker::default());
        let preflight_cache: PreflightCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

        let first_executor = executor.clone();
        let first_node = node.clone();
        let first_diagnostic_factory = diagnostic_factory.clone();
        let first_cleanup_tracker = cleanup_tracker.clone();
        let first_cache = preflight_cache.clone();
        let first = tokio::spawn(async move {
            let vars = HashMap::from([("input", "DIFF")]);
            let cancel = CancellationToken::new();
            let ctx = WorkflowRunContext::default();
            first_executor
                .run_node(
                    "w",
                    &first_node,
                    &vars,
                    "concurrent-preflight-a",
                    &cancel,
                    &ctx,
                    &first_diagnostic_factory,
                    &None,
                    first_cleanup_tracker.as_ref(),
                    None,
                    &first_cache,
                    None,
                )
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), gate.entered.wait())
            .await
            .expect("first preflight configure should reach the concurrency gate");

        let second_vars = HashMap::from([("input", "DIFF")]);
        let second_cancel = CancellationToken::new();
        let second_ctx = WorkflowRunContext::default();
        let second = executor.run_node(
            "w",
            &node,
            &second_vars,
            "concurrent-preflight-b",
            &second_cancel,
            &second_ctx,
            &diagnostic_factory,
            &prompt_dispatch,
            cleanup_tracker.as_ref(),
            None,
            &preflight_cache,
            None,
        );
        tokio::pin!(second);
        if !matches!(futures::poll!(&mut second), std::task::Poll::Pending) {
            gate.release.notify_one();
            panic!("second concurrent first miss should wait on the in-flight preflight cell");
        }
        gate.release.notify_one();

        let first_result = first.await;
        let second_result = second.await;
        let first_output = first_result.unwrap().unwrap();
        let second_output = second_result.unwrap();

        assert!(
            first_output.ok,
            "first real turn should run: {}",
            first_output.text
        );
        assert!(
            second_output.ok,
            "second real turn should run: {}",
            second_output.text
        );
        let prompts = rec.prompts.lock().unwrap().clone();
        assert_eq!(
            prompts
                .iter()
                .filter(|prompt| prompt.as_str() == WORKFLOW_PREFLIGHT_PROMPT)
                .count(),
            2,
            "one rejected+good smoke ladder should be shared by concurrent first miss: {prompts:?}"
        );
        assert_eq!(
            prompts
                .iter()
                .filter(|prompt| prompt.as_str() == "echo DIFF")
                .count(),
            2,
            "both real turns still run after the shared preflight: {prompts:?}"
        );
        assert_eq!(
            registry.invalidates.load(Ordering::SeqCst),
            1,
            "fallback invalidation should happen once for the shared ladder"
        );
    }

    #[tokio::test]
    async fn dispatcher_absent_preflight_config_runs_zero_smoke_turns() {
        let rec = Arc::new(PreflightRec::default());
        let backend = Arc::new(PreflightBackend {
            rec: rec.clone(),
            pong_models: vec!["good".into()],
            configure_gate: None,
        });
        let agent = AgentId::parse("codex").unwrap();
        let registry = Arc::new(SharedBackendRegistry {
            entry: minimal_entry(&agent),
            backend: backend.clone(),
            invalidates: AtomicUsize::new(0),
        });
        let dispatcher = preflight_dispatcher(backend);

        let events = WorkflowExecutor::new(registry)
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "dispatcher-no-preflight".into(),
                CancellationToken::new(),
                WorkflowRunContext::default(),
                dispatcher.clone(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output, _) = node_finished(&events);
        assert!(
            *ok,
            "warm dispatcher should preserve default-off behavior: {output}"
        );
        let prompts = rec.prompts.lock().unwrap().clone();
        assert_eq!(
            prompts
                .iter()
                .filter(|prompt| prompt.as_str() == WORKFLOW_PREFLIGHT_PROMPT)
                .count(),
            0,
            "absent config must not run smoke turns: {prompts:?}"
        );
        assert_eq!(prompts, vec!["echo DIFF".to_string()]);
        assert_eq!(rec.configured_models.lock().unwrap().len(), 0);
        assert_eq!(
            dispatcher.checkout_models.lock().unwrap().clone(),
            vec![None]
        );
    }

    #[tokio::test]
    async fn captures_node_usage_smoke() {
        struct UsageBackend;
        #[async_trait::async_trait]
        impl AgentBackend for UsageBackend {
            async fn prompt(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                Ok(Box::pin(tokio_stream::iter(vec![
                    Ok(Update::Text("HI".into())),
                    Ok(Update::Usage(bridge_core::orch::UsageSnapshot {
                        used: Some(15071),
                        size: Some(258400),
                        cost: None,
                        terminal: None,
                        at_ms: 1,
                    })),
                    Ok(Update::Usage(bridge_core::orch::UsageSnapshot {
                        used: None,
                        size: None,
                        cost: None,
                        terminal: Some(bridge_core::orch::TerminalUsage {
                            total_tokens: 321,
                            input_tokens: Some(300),
                            output_tokens: Some(21),
                            thought_tokens: None,
                            cached_read_tokens: None,
                            cached_write_tokens: None,
                        }),
                        at_ms: 1,
                    })),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])))
            }

            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        struct UReg;
        #[async_trait::async_trait]
        impl AgentRegistry for UReg {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: Arc::new(UsageBackend),
                    lease: Box::new(NoopLease),
                })
            }

            fn default_id(&self) -> AgentId {
                AgentId::parse("codex").unwrap()
            }

            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }

            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }

        let ex = WorkflowExecutor::new(Arc::new(UReg));
        let evs: Vec<_> = ex
            .run(
                one_node_graph(),
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let nf = evs
            .iter()
            .find(|e| matches!(e, WorkflowEvent::NodeFinished { .. }))
            .unwrap();
        match nf {
            WorkflowEvent::NodeFinished { usage: Some(u), .. } => {
                assert_eq!((u.used, u.size), (Some(15071), Some(258400)));
                assert_eq!(
                    u.terminal.as_ref().map(|usage| usage.total_tokens),
                    Some(321)
                );
            }
            other => panic!("expected captured usage, got {other:?}"),
        }
    }

    // A backend that reports Usage and THEN errors mid-stream. Shared by the warm + cold
    // "usage kept on error" regressions (whole-branch review MAJOR-1): the real tokens were
    // consumed, so the usage must survive into NodeFinished even though ok=false.
    struct UsageThenErrBackend {
        used: u64,
    }
    #[async_trait::async_trait]
    impl AgentBackend for UsageThenErrBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            Ok(Box::pin(tokio_stream::iter(vec![
                Ok(Update::Usage(bridge_core::orch::UsageSnapshot {
                    used: Some(self.used),
                    size: Some(100_000),
                    cost: None,
                    terminal: None,
                    at_ms: 1,
                })),
                Err(BridgeError::ConfigInvalid {
                    reason: "boom".into(),
                }),
            ])))
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn cold_usage_kept_when_node_errors_after_usage() {
        struct UReg;
        #[async_trait::async_trait]
        impl AgentRegistry for UReg {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: Arc::new(UsageThenErrBackend { used: 4242 }),
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("codex").unwrap()
            }
            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }
        let ex = WorkflowExecutor::new(Arc::new(UReg));
        let evs: Vec<_> = ex
            .run(
                one_node_graph(),
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let nf = evs
            .iter()
            .find(|e| matches!(e, WorkflowEvent::NodeFinished { .. }))
            .unwrap();
        match nf {
            WorkflowEvent::NodeFinished {
                ok, usage: Some(u), ..
            } => {
                assert!(!ok, "node errored → ok=false");
                assert_eq!(u.used, Some(4242), "usage kept despite the stream error");
            }
            other => panic!("expected NodeFinished with kept usage, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn warm_usage_kept_when_node_errors_after_usage() {
        struct D;
        #[async_trait::async_trait]
        impl WorkflowNodeDispatcher for D {
            async fn checkout(
                &self,
                _wf: &str,
                _n: &WorkflowNode,
                _r: &str,
                _c: &WorkflowRunContext,
            ) -> Result<NodeTurn, BridgeError> {
                Ok(NodeTurn {
                    selection: None,
                    backend: Arc::new(UsageThenErrBackend { used: 777 }),
                    session: SessionId::parse("warm-session").unwrap(),
                    seed: None,
                    cleanup: Box::new(CountingCleanup {
                        calls: Arc::new(AtomicUsize::new(0)),
                        exits: Arc::new(Mutex::new(Vec::new())),
                    }),
                })
            }
        }
        let ex = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: std::collections::HashMap::new(),
        }));
        let evs: Vec<_> = ex
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
                WorkflowRunContext::default(),
                Arc::new(D),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let nf = evs
            .iter()
            .find(|e| matches!(e, WorkflowEvent::NodeFinished { .. }))
            .unwrap();
        match nf {
            WorkflowEvent::NodeFinished {
                ok, usage: Some(u), ..
            } => {
                assert!(!ok, "node errored → ok=false");
                assert_eq!(u.used, Some(777), "warm path keeps usage despite the error");
            }
            other => panic!("expected NodeFinished with kept usage, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ready_backend_error_beats_simultaneous_workflow_cancellation_after_prompt_ownership() {
        struct ReadyErrorAndCancelBackend {
            cancel: CancellationToken,
        }

        #[async_trait::async_trait]
        impl AgentBackend for ReadyErrorAndCancelBackend {
            async fn prompt(
                &self,
                _session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                // The prompt-open future wins its select while making the
                // cancellation branch ready for the immediately following
                // stream-drain select.
                self.cancel.cancel();
                Ok(Box::pin(tokio_stream::iter(vec![Err(
                    BridgeError::StoreFailure,
                )])))
            }

            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        struct ReadyErrorDispatcher {
            cancel: CancellationToken,
            exits: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl WorkflowNodeDispatcher for ReadyErrorDispatcher {
            async fn checkout(
                &self,
                _workflow: &str,
                _node: &WorkflowNode,
                _run: &str,
                _context: &WorkflowRunContext,
            ) -> Result<NodeTurn, BridgeError> {
                Ok(NodeTurn {
                    selection: None,
                    backend: Arc::new(ReadyErrorAndCancelBackend {
                        cancel: self.cancel.clone(),
                    }),
                    session: SessionId::parse("ready-error-and-cancel").unwrap(),
                    seed: None,
                    cleanup: Box::new(CountingCleanup {
                        calls: Arc::new(AtomicUsize::new(0)),
                        exits: self.exits.clone(),
                    }),
                })
            }
        }

        let cancel = CancellationToken::new();
        let exits = Arc::new(Mutex::new(Vec::new()));
        let executor = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: HashMap::new(),
        }));
        let events = executor
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "ready-race".into(),
                cancel.clone(),
                WorkflowRunContext::default(),
                Arc::new(ReadyErrorDispatcher {
                    cancel,
                    exits: exits.clone(),
                }),
            )
            .collect::<Vec<_>>()
            .await;

        assert_eq!(
            exits.lock().unwrap().as_slice(),
            ["error:StoreFailure"],
            "an already-ready backend failure owns the turn before simultaneous cancellation"
        );
        assert_eq!(
            workflow_terminal(&events),
            WorkflowOutcome::Failed,
            "the selected structured failure must also own the public workflow terminal"
        );
    }

    #[tokio::test]
    async fn ready_usage_burst_cannot_starve_workflow_cancellation() {
        struct ReadyUsageAndCancelBackend {
            cancel: CancellationToken,
            updates: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl AgentBackend for ReadyUsageAndCancelBackend {
            async fn prompt(
                &self,
                _session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                self.cancel.cancel();
                let updates = self.updates.clone();
                let ready = futures::stream::iter((0..128).map(move |_| {
                    updates.fetch_add(1, Ordering::SeqCst);
                    Ok(Update::Usage(UsageSnapshot {
                        used: Some(1),
                        size: Some(10),
                        cost: None,
                        terminal: None,
                        at_ms: 0,
                    }))
                }))
                .chain(futures::stream::pending());
                Ok(Box::pin(ready))
            }

            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        struct ReadyUsageDispatcher {
            cancel: CancellationToken,
            updates: Arc<AtomicUsize>,
            exits: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl WorkflowNodeDispatcher for ReadyUsageDispatcher {
            async fn checkout(
                &self,
                _workflow: &str,
                _node: &WorkflowNode,
                _run: &str,
                _context: &WorkflowRunContext,
            ) -> Result<NodeTurn, BridgeError> {
                Ok(NodeTurn {
                    selection: None,
                    backend: Arc::new(ReadyUsageAndCancelBackend {
                        cancel: self.cancel.clone(),
                        updates: self.updates.clone(),
                    }),
                    session: SessionId::parse("ready-usage-and-cancel").unwrap(),
                    seed: None,
                    cleanup: Box::new(CountingCleanup {
                        calls: Arc::new(AtomicUsize::new(0)),
                        exits: self.exits.clone(),
                    }),
                })
            }
        }

        let cancel = CancellationToken::new();
        let updates = Arc::new(AtomicUsize::new(0));
        let exits = Arc::new(Mutex::new(Vec::new()));
        let executor = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: HashMap::new(),
        }));
        let _events = executor
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "ready-usage-cancel".into(),
                cancel.clone(),
                WorkflowRunContext::default(),
                Arc::new(ReadyUsageDispatcher {
                    cancel,
                    updates: updates.clone(),
                    exits: exits.clone(),
                }),
            )
            .collect::<Vec<_>>()
            .await;

        assert_eq!(
            updates.load(Ordering::SeqCst),
            1,
            "ready-result precedence may consume one benign item, then must honor cancellation"
        );
        assert_eq!(exits.lock().unwrap().as_slice(), ["canceled"]);
    }

    #[tokio::test]
    async fn ready_prompt_open_error_beats_cancellation_made_ready_after_precheck() {
        struct ReadyPromptErrorBackend;

        #[async_trait::async_trait]
        impl AgentBackend for ReadyPromptErrorBackend {
            async fn prompt(
                &self,
                _session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                Err(BridgeError::StoreFailure)
            }

            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        struct ReadyPromptErrorDispatcher {
            exits: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl WorkflowNodeDispatcher for ReadyPromptErrorDispatcher {
            async fn checkout(
                &self,
                _workflow: &str,
                _node: &WorkflowNode,
                _run: &str,
                _context: &WorkflowRunContext,
            ) -> Result<NodeTurn, BridgeError> {
                Ok(NodeTurn {
                    selection: None,
                    backend: Arc::new(ReadyPromptErrorBackend),
                    session: SessionId::parse("ready-prompt-error-and-cancel").unwrap(),
                    seed: None,
                    cleanup: Box::new(CountingCleanup {
                        calls: Arc::new(AtomicUsize::new(0)),
                        exits: self.exits.clone(),
                    }),
                })
            }
        }

        struct CancelAfterPrecheckFactory {
            cancel: CancellationToken,
            sink: Arc<RecordingRichSink>,
        }

        impl RichEventSinkFactory for CancelAfterPrecheckFactory {
            fn make(&self, _node: &NodeId) -> Arc<dyn bridge_core::ports::RichEventSink> {
                // `make` runs after run_node's eager cancellation check and
                // immediately before prompt-open ownership is selected. This
                // makes both select branches ready without a scheduler race.
                self.cancel.cancel();
                self.sink.clone()
            }
        }

        let cancel = CancellationToken::new();
        let exits = Arc::new(Mutex::new(Vec::new()));
        let executor = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: HashMap::new(),
        }));
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(CancelAfterPrecheckFactory {
                cancel: cancel.clone(),
                sink: Arc::new(RecordingRichSink::default()),
            })),
            ..WorkflowRunContext::default()
        };

        let events = executor
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "ready-prompt-race".into(),
                cancel,
                context,
                Arc::new(ReadyPromptErrorDispatcher {
                    exits: exits.clone(),
                }),
            )
            .collect::<Vec<_>>()
            .await;

        assert_eq!(
            exits.lock().unwrap().as_slice(),
            ["error:StoreFailure"],
            "an already-ready prompt-open failure owns the turn before simultaneous cancellation"
        );
        assert_eq!(
            workflow_terminal(&events),
            WorkflowOutcome::Failed,
            "the selected prompt-open failure must also own the public workflow terminal"
        );
    }

    struct ColdCleanupResultBackend {
        backend_error: Option<BridgeError>,
        cleanup_error: Option<BridgeError>,
        legacy_forgets: Arc<AtomicUsize>,
        checked_forgets: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for ColdCleanupResultBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let updates = match &self.backend_error {
                Some(error) => vec![Err(error.clone())],
                None => vec![
                    Ok(Update::Text("OK".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".to_owned(),
                        prefix_attestation: Default::default(),
                    }),
                ],
            };
            Ok(Box::pin(tokio_stream::iter(updates)))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn forget_session(&self, _session: &SessionId) {
            self.legacy_forgets.fetch_add(1, Ordering::SeqCst);
        }

        async fn forget_session_checked(
            &self,
            _session: &SessionId,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.checked_forgets.fetch_add(1, Ordering::SeqCst);
            match &self.cleanup_error {
                Some(error) => Err(error.clone()),
                None => Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete),
            }
        }
    }

    #[tokio::test]
    async fn final_review_cold_cleanup_failure_is_primary_only_without_backend_failure() {
        for (backend_error, expected_fragment) in [
            (None, "cleanup failed: StoreFailure"),
            (
                Some(BridgeError::ConfigMismatch { field: "model" }),
                "ConfigMismatch",
            ),
        ] {
            let legacy_forgets = Arc::new(AtomicUsize::new(0));
            let checked_forgets = Arc::new(AtomicUsize::new(0));
            let executor = WorkflowExecutor::new(Arc::new(SingleBackendRegistry {
                backend: Arc::new(ColdCleanupResultBackend {
                    backend_error,
                    cleanup_error: Some(BridgeError::StoreFailure),
                    legacy_forgets: legacy_forgets.clone(),
                    checked_forgets: checked_forgets.clone(),
                }),
            }));
            let events = executor
                .run_with_context(
                    one_node_graph(),
                    "input".into(),
                    "cold-cleanup-result".into(),
                    CancellationToken::new(),
                    WorkflowRunContext::default(),
                )
                .collect::<Vec<_>>()
                .await;
            let (ok, output) = events
                .iter()
                .filter_map(|event| event.as_ref().ok())
                .find_map(|event| match event {
                    WorkflowEvent::NodeFinished { ok, output, .. } => Some((*ok, output.clone())),
                    _ => None,
                })
                .unwrap();
            let terminal = events
                .iter()
                .filter_map(|event| event.as_ref().ok())
                .find_map(|event| match event {
                    WorkflowEvent::Terminal { outcome, .. } => Some(outcome.clone()),
                    _ => None,
                })
                .unwrap();

            assert!(events
                .iter()
                .filter_map(|event| event.as_ref().ok())
                .any(|event| matches!(
                    event,
                    WorkflowEvent::CleanupObserved {
                        disposition: WorkflowCleanupDisposition::Failed,
                        ..
                    }
                )));
            assert!(!ok);
            assert!(output.contains(expected_fragment), "{output}");
            assert_eq!(terminal, WorkflowOutcome::Failed);
            assert_eq!(checked_forgets.load(Ordering::SeqCst), 1);
            assert_eq!(legacy_forgets.load(Ordering::SeqCst), 0);
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ColdTransientSite {
        Configure,
        PromptOpen,
        Stream,
    }

    struct ColdTransientCleanupBackend {
        site: ColdTransientSite,
        configures: AtomicUsize,
        prompts: AtomicUsize,
        cleanups: Mutex<Vec<(&'static str, Arc<dyn DiagnosticObserver>)>>,
        cleanup_result: Result<BackendCleanupDispositionV1, BridgeError>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for ColdTransientCleanupBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let call = self.prompts.fetch_add(1, Ordering::SeqCst);
            match (self.site, call) {
                (ColdTransientSite::PromptOpen, 0) => Err(BridgeError::AgentTimedOut),
                (ColdTransientSite::Stream, 0) => Ok(Box::pin(tokio_stream::iter(vec![Err(
                    BridgeError::AgentTimedOut,
                )]))),
                _ => Ok(Box::pin(tokio_stream::iter(vec![
                    Ok(Update::Text("OK".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".to_owned(),
                        prefix_attestation: Default::default(),
                    }),
                ]))),
            }
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn configure_session(
            &self,
            _session: &SessionId,
            _spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            let call = self.configures.fetch_add(1, Ordering::SeqCst);
            if self.site == ColdTransientSite::Configure && call == 0 {
                Err(BridgeError::AgentTimedOut)
            } else {
                Ok(())
            }
        }

        async fn forget_session_observed(
            &self,
            _session: &SessionId,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.cleanups.lock().unwrap().push(("forget", observer));
            Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete)
        }

        async fn release_session_observed(
            &self,
            _session: &SessionId,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.cleanups.lock().unwrap().push(("release", observer));
            self.cleanup_result.clone()
        }
    }

    struct ColdTransientRetryRegistry {
        backend: Arc<ColdTransientCleanupBackend>,
        resolutions: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for ColdTransientRetryRegistry {
        async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
            panic!("cold retry must use resolve_observed")
        }

        async fn resolve_observed(
            &self,
            id: &AgentId,
            _observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<Resolved, BridgeError> {
            self.resolutions.fetch_add(1, Ordering::SeqCst);
            Ok(Resolved {
                entry: Arc::new(minimal_entry(id)),
                backend: self.backend.clone(),
                lease: Box::new(NoopLease),
            })
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }

        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn invalidate(&self, _agent: &AgentId) {}

        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    async fn assert_cleanup_result_vetoes_transient_retry(
        site: ColdTransientSite,
        cleanup_result: Result<BackendCleanupDispositionV1, BridgeError>,
    ) {
        let backend = Arc::new(ColdTransientCleanupBackend {
            site,
            configures: AtomicUsize::new(0),
            prompts: AtomicUsize::new(0),
            cleanups: Mutex::new(Vec::new()),
            cleanup_result,
        });
        let registry = Arc::new(ColdTransientRetryRegistry {
            backend: backend.clone(),
            resolutions: AtomicUsize::new(0),
        });
        let factory = Arc::new(RecordingDiagnosticFactory::default());
        let events = WorkflowExecutor::new(registry.clone())
            .run_with_diagnostic_context(
                retry_graph(Some(retry_policy(2, 0))),
                "input".into(),
                "cold-cleanup-veto".into(),
                CancellationToken::new(),
                WorkflowDiagnosticContext::new(WorkflowRunContext::default(), factory.clone()),
            )
            .collect::<Vec<_>>()
            .await;
        let output = events
            .iter()
            .filter_map(|event| event.as_ref().ok())
            .find_map(|event| match event {
                WorkflowEvent::Terminal { output, .. } => Some(output),
                _ => None,
            })
            .unwrap();
        let made = factory.made.lock().unwrap();
        let cleanups = backend.cleanups.lock().unwrap();

        assert_eq!(workflow_terminal(&events), WorkflowOutcome::Failed);
        assert!(output.contains("AgentTimedOut"), "{site:?}: {output}");
        assert!(!output.contains("StoreFailure"), "{site:?}: {output}");
        assert_eq!(registry.resolutions.load(Ordering::SeqCst), 1, "{site:?}");
        assert_eq!(backend.configures.load(Ordering::SeqCst), 1, "{site:?}");
        assert_eq!(
            backend.prompts.load(Ordering::SeqCst),
            usize::from(site != ColdTransientSite::Configure),
            "{site:?}"
        );
        assert_eq!(made.len(), 1, "{site:?}");
        assert_eq!(cleanups.len(), 1, "{site:?}");
        assert_eq!(cleanups[0].0, "release", "{site:?}");
        assert!(Arc::ptr_eq(&made[0].2, &cleanups[0].1), "{site:?}");
    }

    #[tokio::test]
    async fn final_review_configure_cleanup_failure_vetoes_transient_retry() {
        assert_cleanup_result_vetoes_transient_retry(
            ColdTransientSite::Configure,
            Err(BridgeError::StoreFailure),
        )
        .await;
    }

    #[tokio::test]
    async fn final_review_prompt_open_cleanup_failure_vetoes_transient_retry() {
        assert_cleanup_result_vetoes_transient_retry(
            ColdTransientSite::PromptOpen,
            Err(BridgeError::StoreFailure),
        )
        .await;
    }

    #[tokio::test]
    async fn final_review_stream_cleanup_failure_vetoes_transient_retry() {
        assert_cleanup_result_vetoes_transient_retry(
            ColdTransientSite::Stream,
            Err(BridgeError::StoreFailure),
        )
        .await;
    }

    #[tokio::test]
    async fn task_g_unknown_cleanup_disposition_vetoes_every_transient_redispatch() {
        for site in [
            ColdTransientSite::Configure,
            ColdTransientSite::PromptOpen,
            ColdTransientSite::Stream,
        ] {
            assert_cleanup_result_vetoes_transient_retry(
                site,
                Ok(BackendCleanupDispositionV1::Unknown),
            )
            .await;
        }
    }
    enum ColdReadyRace {
        PromptOpenError,
        StreamError,
        CancellationOnly,
    }

    struct ColdReadyRaceBackend {
        cancel: CancellationToken,
        race: ColdReadyRace,
    }

    #[async_trait::async_trait]
    impl AgentBackend for ColdReadyRaceBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            match self.race {
                ColdReadyRace::PromptOpenError => Err(BridgeError::StoreFailure),
                ColdReadyRace::StreamError => {
                    self.cancel.cancel();
                    Ok(Box::pin(tokio_stream::iter(vec![Err(
                        BridgeError::StoreFailure,
                    )])))
                }
                ColdReadyRace::CancellationOnly => {
                    self.cancel.cancel();
                    Ok(Box::pin(futures::stream::pending()))
                }
            }
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct ColdCancelAfterPrecheckFactory {
        cancel: CancellationToken,
        sink: Arc<RecordingRichSink>,
    }

    impl RichEventSinkFactory for ColdCancelAfterPrecheckFactory {
        fn make(&self, _node: &NodeId) -> Arc<dyn bridge_core::ports::RichEventSink> {
            self.cancel.cancel();
            self.sink.clone()
        }
    }

    async fn run_cold_ready_race(
        race: ColdReadyRace,
        cancel_before_prompt_poll: bool,
    ) -> Vec<Result<WorkflowEvent, BridgeError>> {
        let cancel = CancellationToken::new();
        let executor = WorkflowExecutor::new(Arc::new(SingleBackendRegistry {
            backend: Arc::new(ColdReadyRaceBackend {
                cancel: cancel.clone(),
                race,
            }),
        }));
        let context = WorkflowRunContext {
            make_rich_sink: cancel_before_prompt_poll.then(|| {
                Arc::new(ColdCancelAfterPrecheckFactory {
                    cancel: cancel.clone(),
                    sink: Arc::new(RecordingRichSink::default()),
                }) as Arc<dyn RichEventSinkFactory>
            }),
            ..WorkflowRunContext::default()
        };
        executor
            .run_with_context(
                one_node_graph(),
                "input".into(),
                "cold-ready-race".into(),
                cancel,
                context,
            )
            .collect::<Vec<_>>()
            .await
    }

    fn workflow_terminal(events: &[Result<WorkflowEvent, BridgeError>]) -> WorkflowOutcome {
        events
            .iter()
            .filter_map(|event| event.as_ref().ok())
            .find_map(|event| match event {
                WorkflowEvent::Terminal { outcome, .. } => Some(outcome.clone()),
                _ => None,
            })
            .unwrap()
    }

    #[tokio::test]
    async fn final_review_cold_ready_prompt_open_error_beats_cancellation() {
        let events = run_cold_ready_race(ColdReadyRace::PromptOpenError, true).await;
        assert_eq!(workflow_terminal(&events), WorkflowOutcome::Failed);
    }

    #[tokio::test]
    async fn final_review_cold_ready_stream_error_beats_cancellation() {
        let events = run_cold_ready_race(ColdReadyRace::StreamError, false).await;
        assert_eq!(workflow_terminal(&events), WorkflowOutcome::Failed);
    }

    #[tokio::test]
    async fn final_review_cold_pending_stream_still_yields_to_cancellation() {
        let events = run_cold_ready_race(ColdReadyRace::CancellationOnly, false).await;
        assert_eq!(workflow_terminal(&events), WorkflowOutcome::Canceled);
    }

    struct ColdCancellationCleanupBackend {
        cancel: CancellationToken,
        cancel_error: Option<BridgeError>,
        cleanup_error: Option<BridgeError>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for ColdCancellationCleanupBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.cancel.cancel();
            Ok(Box::pin(futures::stream::pending()))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            match &self.cancel_error {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }

        async fn forget_session_checked(
            &self,
            _session: &SessionId,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            match &self.cleanup_error {
                Some(error) => Err(error.clone()),
                None => Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete),
            }
        }
    }

    #[tokio::test]
    async fn final_review_cold_cancellation_surfaces_cancel_or_cleanup_failure() {
        for (cancel_error, cleanup_error, expected) in [
            (None, None, WorkflowOutcome::Canceled),
            (
                Some(BridgeError::StoreFailure),
                None,
                WorkflowOutcome::Failed,
            ),
            (
                None,
                Some(BridgeError::StoreFailure),
                WorkflowOutcome::Failed,
            ),
        ] {
            let cancel = CancellationToken::new();
            let executor = WorkflowExecutor::new(Arc::new(SingleBackendRegistry {
                backend: Arc::new(ColdCancellationCleanupBackend {
                    cancel: cancel.clone(),
                    cancel_error,
                    cleanup_error,
                }),
            }));
            let events = executor
                .run_with_context(
                    one_node_graph(),
                    "input".into(),
                    "cold-cancel-cleanup".into(),
                    cancel,
                    WorkflowRunContext::default(),
                )
                .collect::<Vec<_>>()
                .await;
            assert_eq!(workflow_terminal(&events), expected);
        }
    }

    struct ColdPendingPromptCleanupBackend {
        checked_forgets: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for ColdPendingPromptCleanupBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            std::future::pending().await
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn forget_session_checked(
            &self,
            _session: &SessionId,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.checked_forgets.fetch_add(1, Ordering::SeqCst);
            Err(BridgeError::StoreFailure)
        }
    }

    #[tokio::test]
    async fn final_review_cold_prompt_open_cancellation_surfaces_cleanup_failure() {
        let cancel = CancellationToken::new();
        let checked_forgets = Arc::new(AtomicUsize::new(0));
        let executor = WorkflowExecutor::new(Arc::new(SingleBackendRegistry {
            backend: Arc::new(ColdPendingPromptCleanupBackend {
                checked_forgets: checked_forgets.clone(),
            }),
        }));
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(ColdCancelAfterPrecheckFactory {
                cancel: cancel.clone(),
                sink: Arc::new(RecordingRichSink::default()),
            })),
            ..WorkflowRunContext::default()
        };
        let events = executor
            .run_with_context(
                one_node_graph(),
                "input".into(),
                "cold-prompt-cancel-cleanup".into(),
                cancel,
                context,
            )
            .collect::<Vec<_>>()
            .await;
        let output = events
            .iter()
            .filter_map(|event| event.as_ref().ok())
            .find_map(|event| match event {
                WorkflowEvent::Terminal { output, .. } => Some(output),
                _ => None,
            })
            .unwrap();

        assert_eq!(workflow_terminal(&events), WorkflowOutcome::Failed);
        assert!(output.contains("cleanup failed: StoreFailure"), "{output}");
        assert_eq!(checked_forgets.load(Ordering::SeqCst), 1);
    }

    #[derive(Clone, Copy)]
    enum ColdBenignUpdate {
        Text,
        Permission,
        Usage,
    }

    struct ColdReadyBenignBackend {
        cancel: CancellationToken,
        updates: Arc<AtomicUsize>,
        update: ColdBenignUpdate,
    }

    #[async_trait::async_trait]
    impl AgentBackend for ColdReadyBenignBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.cancel.cancel();
            let updates = self.updates.clone();
            let update = self.update;
            let stream = futures::stream::iter((0..128).map(move |_| {
                updates.fetch_add(1, Ordering::SeqCst);
                Ok(match update {
                    ColdBenignUpdate::Text => Update::Text("ready".to_owned()),
                    ColdBenignUpdate::Permission => {
                        Update::Permission(PermissionRequest::with_id("ready-permission", false))
                    }
                    ColdBenignUpdate::Usage => Update::Usage(UsageSnapshot {
                        used: Some(1),
                        size: Some(10),
                        cost: None,
                        terminal: None,
                        at_ms: 0,
                    }),
                })
            }))
            .chain(futures::stream::pending());
            Ok(Box::pin(stream))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn final_review_cold_ready_benign_item_checks_cancellation_before_repolling() {
        for update in [
            ColdBenignUpdate::Text,
            ColdBenignUpdate::Permission,
            ColdBenignUpdate::Usage,
        ] {
            let cancel = CancellationToken::new();
            let updates = Arc::new(AtomicUsize::new(0));
            let executor = WorkflowExecutor::new(Arc::new(SingleBackendRegistry {
                backend: Arc::new(ColdReadyBenignBackend {
                    cancel: cancel.clone(),
                    updates: updates.clone(),
                    update,
                }),
            }));
            let events = executor
                .run_with_context(
                    one_node_graph(),
                    "input".into(),
                    "cold-ready-benign".into(),
                    cancel,
                    WorkflowRunContext::default(),
                )
                .collect::<Vec<_>>()
                .await;

            assert_eq!(updates.load(Ordering::SeqCst), 1);
            assert_eq!(workflow_terminal(&events), WorkflowOutcome::Canceled);
        }
    }

    struct ResultCleanup {
        result: Result<(), BridgeError>,
        exits: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl NodeTurnCleanup for ResultCleanup {
        async fn on_exit(self: Box<Self>, _exit: NodeTurnExit) {
            panic!("observed workflow execution must use result-bearing cleanup")
        }

        async fn on_exit_observed(
            self: Box<Self>,
            exit: NodeTurnExit,
            _observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<(), BridgeError> {
            self.exits.lock().unwrap().push(match exit {
                NodeTurnExit::Normal => "normal".to_owned(),
                NodeTurnExit::Canceled => "canceled".to_owned(),
                NodeTurnExit::Error(error) => format!("error:{error:?}"),
            });
            self.result
        }
    }

    struct ImmediateResultBackend {
        error: Option<BridgeError>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for ImmediateResultBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let updates = match &self.error {
                Some(error) => vec![Err(error.clone())],
                None => vec![
                    Ok(Update::Text("OK".into())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".to_owned(),
                        prefix_attestation: Default::default(),
                    }),
                ],
            };
            Ok(Box::pin(tokio_stream::iter(updates)))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct ResultCleanupDispatcher {
        backend_error: Option<BridgeError>,
        cleanup_error: BridgeError,
        exits: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for ResultCleanupDispatcher {
        async fn checkout(
            &self,
            _workflow: &str,
            _node: &WorkflowNode,
            _run: &str,
            _context: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            Ok(NodeTurn {
                selection: None,
                backend: Arc::new(ImmediateResultBackend {
                    error: self.backend_error.clone(),
                }),
                session: SessionId::parse("result-bearing-cleanup").unwrap(),
                seed: None,
                cleanup: Box::new(ResultCleanup {
                    result: Err(self.cleanup_error.clone()),
                    exits: self.exits.clone(),
                }),
            })
        }
    }

    #[tokio::test]
    async fn cleanup_failure_is_primary_only_without_an_earlier_backend_failure() {
        for (backend_error, expected_fragment) in [
            (None, "cleanup failed: StoreFailure"),
            (
                Some(BridgeError::ConfigMismatch { field: "model" }),
                "ConfigMismatch",
            ),
        ] {
            let exits = Arc::new(Mutex::new(Vec::new()));
            let executor = WorkflowExecutor::new(Arc::new(FakeRegistry {
                backends: HashMap::new(),
            }));
            let events = executor
                .run_with_context_and_dispatcher(
                    one_node_graph(),
                    "DIFF".into(),
                    "cleanup-result".into(),
                    CancellationToken::new(),
                    WorkflowRunContext::default(),
                    Arc::new(ResultCleanupDispatcher {
                        backend_error,
                        cleanup_error: BridgeError::StoreFailure,
                        exits: exits.clone(),
                    }),
                )
                .collect::<Vec<_>>()
                .await;
            let finished = events
                .iter()
                .filter_map(|event| event.as_ref().ok())
                .find_map(|event| match event {
                    WorkflowEvent::NodeFinished { ok, output, .. } => Some((*ok, output.clone())),
                    _ => None,
                })
                .unwrap();
            assert!(!finished.0);
            assert!(events
                .iter()
                .filter_map(|event| event.as_ref().ok())
                .any(|event| matches!(
                    event,
                    WorkflowEvent::CleanupObserved {
                        disposition: WorkflowCleanupDisposition::Failed,
                        ..
                    }
                )));
            assert!(finished.1.contains(expected_fragment), "{}", finished.1);
            assert_eq!(exits.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn costs_table_renders_per_field_with_n_a() {
        use bridge_core::orch::{UsageCost, UsageSnapshot};

        let rows = vec![
            (
                "codexer".to_string(),
                Some(UsageSnapshot {
                    used: Some(15071),
                    size: Some(258400),
                    cost: None,
                    terminal: None,
                    at_ms: 0,
                }),
            ),
            (
                "clauder".to_string(),
                Some(UsageSnapshot {
                    used: Some(8200),
                    size: Some(200000),
                    cost: Some(UsageCost {
                        amount: 0.03,
                        currency: "USD".into(),
                    }),
                    terminal: None,
                    at_ms: 0,
                }),
            ),
            ("dead".to_string(), None),
        ];

        let table = render_costs_table(&rows);
        assert!(table.contains("| source | used | size | windowFraction | cost |"));
        assert!(table.contains("| codexer | 15071 | 258400 | 0.0583 |"));
        assert!(table.contains("| clauder | 8200 | 200000 | 0.0410 | 0.03 USD |"));
        assert!(table.contains("| dead | n/a | n/a | n/a | n/a |"));
    }

    #[test]
    fn weights_render_sorted() {
        let mut weights = std::collections::BTreeMap::new();
        weights.insert("risk".to_string(), 0.3);
        weights.insert("benefit".to_string(), 0.4);

        let out = render_weights(&Some(crate::graph::PanelConfig { weights }));

        assert_eq!(out, "- benefit: 0.4\n- risk: 0.3\n");
        assert_eq!(render_weights(&None), "(no weights configured)");
    }

    pub(super) struct CountingCleanup {
        pub calls: Arc<AtomicUsize>,
        pub exits: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl NodeTurnCleanup for CountingCleanup {
        async fn on_exit(self: Box<Self>, exit: NodeTurnExit) {
            let label = match exit {
                NodeTurnExit::Normal => "normal".to_string(),
                NodeTurnExit::Canceled => "canceled".to_string(),
                NodeTurnExit::Error(e) => format!("error:{e:?}"),
            };
            self.exits.lock().unwrap().push(label);
            self.calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(super) struct FakeDispatcher {
        pub calls: Arc<AtomicUsize>,
        pub exits: Arc<Mutex<Vec<String>>>,
        pub rec: Arc<Rec>,
        pub session: SessionId,
        pub seed: Option<String>,
    }

    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for FakeDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(NodeTurn {
                selection: None,
                backend: Arc::new(FakeBackend {
                    reply: "WARM".into(),
                    rec: self.rec.clone(),
                }),
                session: self.session.clone(),
                seed: self.seed.clone(),
                cleanup: Box::new(CountingCleanup {
                    calls: self.calls.clone(),
                    exits: self.exits.clone(),
                }),
            })
        }
    }

    #[tokio::test]
    async fn node_turn_cleanup_trait_object_runs_on_exit() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exits = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = FakeDispatcher {
            calls: calls.clone(),
            exits: exits.clone(),
            rec: Arc::new(Rec::default()),
            session: SessionId::parse("workflow-w-only-run1").unwrap(),
            seed: None,
        };
        let graph = one_node_graph();
        let turn = dispatcher
            .checkout("w", &graph.nodes[0], "run1", &WorkflowRunContext::default())
            .await
            .unwrap();

        turn.cleanup.on_exit(NodeTurnExit::Normal).await;

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(exits.lock().unwrap().as_slice(), ["normal"]);
    }

    #[tokio::test]
    async fn warm_dispatch_no_forget() {
        let rec = Arc::new(Rec::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let exits = Arc::new(Mutex::new(Vec::new()));
        let session = SessionId::parse("warm-session").unwrap();
        let dispatcher = Arc::new(FakeDispatcher {
            calls: calls.clone(),
            exits: exits.clone(),
            rec: rec.clone(),
            session: session.clone(),
            seed: None,
        });
        let ex = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: std::collections::HashMap::new(),
        }));

        let events: Vec<_> = ex
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "run1".into(),
                CancellationToken::new(),
                WorkflowRunContext::default(),
                dispatcher,
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        assert!(matches!(
            events.last().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output
            } if output == "WARM"
        ));
        assert_eq!(*rec.forgets.lock().unwrap(), 0, "warm path must not forget");
        assert!(matches!(
            &events[events.len() - 2],
            WorkflowEvent::CleanupObserved {
                disposition: WorkflowCleanupDisposition::Complete,
                ..
            }
        ));
        assert_eq!(rec.prompt_sessions.lock().unwrap().as_slice(), [session]);
        assert_eq!(exits.lock().unwrap().as_slice(), ["normal"]);
    }

    #[tokio::test]
    async fn warm_seed_prepended() {
        let rec = Arc::new(Rec::default());
        let dispatcher = Arc::new(FakeDispatcher {
            calls: Arc::new(AtomicUsize::new(0)),
            exits: Arc::new(Mutex::new(Vec::new())),
            rec: rec.clone(),
            session: SessionId::parse("warm-session").unwrap(),
            seed: Some("S".into()),
        });
        let ex = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: std::collections::HashMap::new(),
        }));

        let _events: Vec<_> = ex
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "run1".into(),
                CancellationToken::new(),
                WorkflowRunContext::default(),
                dispatcher,
            )
            .collect::<Vec<_>>()
            .await;

        let parts = rec.prompt_parts.lock().unwrap();
        assert_eq!(
            parts[0][0].text,
            "[Summary of earlier context in this session]\nS"
        );
        assert_eq!(parts[0][1].text, "echo DIFF");
    }

    #[tokio::test]
    async fn dispatcher_cancel_drains() {
        use tokio::sync::Notify;

        struct Shared {
            entered: AtomicUsize,
            exits: Mutex<Vec<String>>,
            both_in_flight: Notify,
        }
        struct PendingWarmBackend {
            shared: Arc<Shared>,
        }
        #[async_trait::async_trait]
        impl AgentBackend for PendingWarmBackend {
            async fn prompt(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                if self.shared.entered.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                    self.shared.both_in_flight.notify_one();
                }
                Ok(Box::pin(futures::stream::pending()))
            }
            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                panic!("warm in-drain cancel is owned by cleanup")
            }
        }
        struct ExitCleanup {
            shared: Arc<Shared>,
        }
        #[async_trait::async_trait]
        impl NodeTurnCleanup for ExitCleanup {
            async fn on_exit(self: Box<Self>, exit: NodeTurnExit) {
                let label = match exit {
                    NodeTurnExit::Normal => "normal",
                    NodeTurnExit::Canceled => "canceled",
                    NodeTurnExit::Error(_) => "error",
                };
                self.shared.exits.lock().unwrap().push(label.to_string());
            }
        }
        struct WarmPendingDispatcher {
            shared: Arc<Shared>,
        }
        #[async_trait::async_trait]
        impl WorkflowNodeDispatcher for WarmPendingDispatcher {
            async fn checkout(
                &self,
                _wf_id: &str,
                node: &WorkflowNode,
                _run_id: &str,
                _ctx: &WorkflowRunContext,
            ) -> Result<NodeTurn, BridgeError> {
                Ok(NodeTurn {
                    selection: None,
                    backend: Arc::new(PendingWarmBackend {
                        shared: self.shared.clone(),
                    }),
                    session: SessionId::parse(format!("warm-{}", node.id.as_str())).unwrap(),
                    seed: None,
                    cleanup: Box::new(ExitCleanup {
                        shared: self.shared.clone(),
                    }),
                })
            }
        }

        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("g").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("t").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{a}}{{b}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap(), NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let shared = Arc::new(Shared {
            entered: AtomicUsize::new(0),
            exits: Mutex::new(Vec::new()),
            both_in_flight: Notify::new(),
        });
        let token = CancellationToken::new();
        let t2 = token.clone();
        let s2 = shared.clone();
        tokio::spawn(async move {
            if s2.entered.load(Ordering::SeqCst) < 2 {
                s2.both_in_flight.notified().await;
            }
            t2.cancel();
        });
        let ex = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: std::collections::HashMap::new(),
        }));

        let events: Vec<_> = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            ex.run_with_context_and_dispatcher(
                graph,
                "x".into(),
                "r".into(),
                token,
                WorkflowRunContext::default(),
                Arc::new(WarmPendingDispatcher {
                    shared: shared.clone(),
                }),
            )
            .collect::<Vec<_>>(),
        )
        .await
        .expect("warm cancel must drain in-flight nodes")
        .into_iter()
        .map(|r| r.unwrap())
        .collect();

        assert!(matches!(
            events.last().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Canceled,
                ..
            }
        ));
        assert_eq!(
            shared.exits.lock().unwrap().as_slice(),
            ["canceled", "canceled"]
        );
    }

    #[tokio::test]
    async fn warm_done_cancelled_finishes_not_cancels() {
        struct DoneCancelledBackend {
            rec: Arc<Rec>,
        }
        #[async_trait::async_trait]
        impl AgentBackend for DoneCancelledBackend {
            async fn prompt(
                &self,
                s: &SessionId,
                parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                self.rec.prompt_sessions.lock().unwrap().push(s.clone());
                self.rec.prompt_parts.lock().unwrap().push(parts);
                Ok(Box::pin(tokio_stream::iter(vec![Ok(Update::Done {
                    stop_reason: STOP_REASON_CANCELLED.into(),
                    prefix_attestation: Default::default(),
                })])))
            }
            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                *self.rec.cancels.lock().unwrap() += 1;
                Ok(())
            }
        }
        struct DoneCancelledDispatcher {
            rec: Arc<Rec>,
            exits: Arc<Mutex<Vec<String>>>,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl WorkflowNodeDispatcher for DoneCancelledDispatcher {
            async fn checkout(
                &self,
                _wf_id: &str,
                _node: &WorkflowNode,
                _run_id: &str,
                _ctx: &WorkflowRunContext,
            ) -> Result<NodeTurn, BridgeError> {
                Ok(NodeTurn {
                    selection: None,
                    backend: Arc::new(DoneCancelledBackend {
                        rec: self.rec.clone(),
                    }),
                    session: SessionId::parse("warm-session").unwrap(),
                    seed: None,
                    cleanup: Box::new(CountingCleanup {
                        calls: self.calls.clone(),
                        exits: self.exits.clone(),
                    }),
                })
            }
        }

        let rec = Arc::new(Rec::default());
        let exits = Arc::new(Mutex::new(Vec::new()));
        let rich_sink = Arc::new(FailingRichSink::default());
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(FailingRichFactory {
                sink: rich_sink.clone(),
            })),
            ..WorkflowRunContext::default()
        };
        let ex = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: std::collections::HashMap::new(),
        }));
        let events: Vec<_> = ex
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "run1".into(),
                CancellationToken::new(),
                context,
                Arc::new(DoneCancelledDispatcher {
                    rec: rec.clone(),
                    exits: exits.clone(),
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        assert!(matches!(
            events
                .iter()
                .find(|e| matches!(e, WorkflowEvent::NodeFinished { .. }))
                .unwrap(),
            WorkflowEvent::NodeFinished { ok: false, .. }
        ));
        assert_eq!(*rec.cancels.lock().unwrap(), 0);
        assert_eq!(exits.lock().unwrap().as_slice(), ["normal"]);
        assert_eq!(rich_sink.flushes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn warm_cancel_after_checkout_finishes_no_prompt_no_cancel() {
        struct CancelAfterCheckoutDispatcher {
            token: CancellationToken,
            rec: Arc<Rec>,
            exits: Arc<Mutex<Vec<String>>>,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl WorkflowNodeDispatcher for CancelAfterCheckoutDispatcher {
            async fn checkout(
                &self,
                _wf_id: &str,
                _node: &WorkflowNode,
                _run_id: &str,
                _ctx: &WorkflowRunContext,
            ) -> Result<NodeTurn, BridgeError> {
                self.token.cancel();
                Ok(NodeTurn {
                    selection: None,
                    backend: Arc::new(FakeBackend {
                        reply: "UNUSED".into(),
                        rec: self.rec.clone(),
                    }),
                    session: SessionId::parse("warm-session").unwrap(),
                    seed: None,
                    cleanup: Box::new(CountingCleanup {
                        calls: self.calls.clone(),
                        exits: self.exits.clone(),
                    }),
                })
            }
        }

        let rec = Arc::new(Rec::default());
        let exits = Arc::new(Mutex::new(Vec::new()));
        let token = CancellationToken::new();
        let ex = WorkflowExecutor::new(Arc::new(FakeRegistry {
            backends: std::collections::HashMap::new(),
        }));

        let events: Vec<_> = ex
            .run_with_context_and_dispatcher(
                one_node_graph(),
                "DIFF".into(),
                "run1".into(),
                token.clone(),
                WorkflowRunContext::default(),
                Arc::new(CancelAfterCheckoutDispatcher {
                    token,
                    rec: rec.clone(),
                    exits: exits.clone(),
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        assert!(matches!(
            events.last().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Canceled,
                ..
            }
        ));
        assert!(rec.prompt_parts.lock().unwrap().is_empty(), "no prompt");
        assert_eq!(*rec.cancels.lock().unwrap(), 0);
        assert_eq!(exits.lock().unwrap().as_slice(), ["normal"]);
    }

    #[tokio::test]
    async fn single_node_configures_renders_concatenates() {
        let rec = Arc::new(Rec::default());
        let reg = Arc::new(FakeRegistry {
            backends: [("codex".to_string(), ("HELLO".to_string(), rec.clone()))].into(),
        });
        let ex = WorkflowExecutor::new(reg);
        let mut events: Vec<WorkflowEvent> = ex
            .run(
                one_node_graph(),
                "DIFF".into(),
                "run1".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let term = events.pop().unwrap();
        assert!(
            matches!(term, WorkflowEvent::Terminal { outcome: WorkflowOutcome::Completed, output } if output == "HELLO")
        );
        assert!(*rec.configured.lock().unwrap(), "configure_session called");
        assert_eq!(
            rec.prompts.lock().unwrap()[0],
            "echo DIFF",
            "template rendered with {{input}}"
        );
    }

    #[tokio::test]
    async fn cold_configure_error_fails_node_without_prompting() {
        struct CfgErrBackend {
            rec: Arc<Rec>,
            checked_forgets: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl AgentBackend for CfgErrBackend {
            async fn prompt(
                &self,
                _s: &SessionId,
                parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                self.rec
                    .prompts
                    .lock()
                    .unwrap()
                    .push(parts.iter().map(|p| p.text.clone()).collect());
                Ok(Box::pin(tokio_stream::iter(Vec::<
                    Result<Update, BridgeError>,
                >::new())))
            }

            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }

            async fn configure_session(
                &self,
                _s: &SessionId,
                _spec: &SessionSpec,
            ) -> Result<(), BridgeError> {
                Err(BridgeError::ConfigInvalid {
                    reason: "worktree add failed".into(),
                })
            }

            async fn forget_session(&self, _s: &SessionId) {
                *self.rec.forgets.lock().unwrap() += 1;
            }

            async fn forget_session_checked(
                &self,
                _s: &SessionId,
            ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
                self.checked_forgets.fetch_add(1, Ordering::SeqCst);
                Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete)
            }
        }

        struct CfgErrReg {
            rec: Arc<Rec>,
            checked_forgets: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl AgentRegistry for CfgErrReg {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: Arc::new(CfgErrBackend {
                        rec: self.rec.clone(),
                        checked_forgets: self.checked_forgets.clone(),
                    }),
                    lease: Box::new(NoopLease),
                })
            }

            fn default_id(&self) -> AgentId {
                AgentId::parse("codex").unwrap()
            }

            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }

            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }

        let rec = Arc::new(Rec::default());
        let checked_forgets = Arc::new(AtomicUsize::new(0));
        let ex = WorkflowExecutor::new(Arc::new(CfgErrReg {
            rec: rec.clone(),
            checked_forgets: checked_forgets.clone(),
        }));
        let events: Vec<WorkflowEvent> = ex
            .run(
                one_node_graph(),
                "DIFF".into(),
                "run1".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let nf = events
            .iter()
            .find(|e| matches!(e, WorkflowEvent::NodeFinished { .. }))
            .unwrap();
        match nf {
            WorkflowEvent::NodeFinished { ok, output, .. } => {
                assert!(!ok, "configure error must fail the node");
                assert!(
                    output.starts_with("[node only failed: configure "),
                    "unexpected node output: {output}"
                );
            }
            other => panic!("expected NodeFinished, got {other:?}"),
        }
        assert!(
            rec.prompts.lock().unwrap().is_empty(),
            "prompt must not run after configure_session fails"
        );
        assert_eq!(
            *rec.forgets.lock().unwrap(),
            0,
            "configure_session error must not fall back to result-discarding legacy cleanup"
        );
        assert_eq!(
            checked_forgets.load(Ordering::SeqCst),
            1,
            "configure_session error must use result-bearing cleanup"
        );
    }

    #[tokio::test]
    async fn cold_path_unchanged() {
        // The `None` (cold) branch must be byte-identical to pre-Slice-5 behavior: the cold session id
        // `workflow-{wf}-{node}-{run_id}` AND `forget_session` at the end (NOT the warm dispatcher path).
        let rec = Arc::new(Rec::default());
        let reg = Arc::new(FakeRegistry {
            backends: [("codex".to_string(), ("HELLO".to_string(), rec.clone()))].into(),
        });
        let ex = WorkflowExecutor::new(reg);
        let _events: Vec<WorkflowEvent> = ex
            .run(
                one_node_graph(),
                "DIFF".into(),
                "run1".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            rec.prompt_sessions.lock().unwrap().as_slice(),
            [SessionId::parse("workflow-w-only-run1").unwrap()],
            "cold path uses the cold workflow-wf-node-runid session id"
        );
        assert_eq!(
            *rec.forgets.lock().unwrap(),
            1,
            "cold path forgets the session (no warm keep-alive)"
        );
    }

    fn review_graph() -> Arc<WorkflowGraph> {
        let n = |id: &str, ag: &str, ins: &[&str], tpl: &str| WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: NodeId::parse(id).unwrap(),
            agent: AgentId::parse(ag).unwrap(),
            prompt_template: tpl.into(),
            inputs: ins.iter().map(|i| NodeId::parse(*i).unwrap()).collect(),
            retry: None,
            harvest_sanitization: None,
        };
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("code-review").unwrap(),
            nodes: vec![
                n("codex", "codex", &[], "review {{input}}"),
                n("claude", "claude", &[], "review {{input}}"),
                n(
                    "synth",
                    "synth",
                    &["codex", "claude"],
                    "merge {{codex}} + {{claude}} for {{input}}\n{{workflow.costs}}",
                ),
            ],
            panel: None,
            controls: None,
        })
    }

    #[tokio::test]
    async fn single_input_node_renders_draft_alias() {
        // A refine node with exactly one input can reference its predecessor's output as {{draft}}
        // (so one shared refine prompt serves legs whose draft nodes have distinct ids).
        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("refine").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("draftnode").unwrap(),
                    agent: AgentId::parse("codex").unwrap(),
                    prompt_template: "draft {{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("refinenode").unwrap(),
                    agent: AgentId::parse("claude").unwrap(),
                    prompt_template: "refine against {{draft}} for {{input}}".into(),
                    inputs: vec![NodeId::parse("draftnode").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let mk = |reply: &str| (reply.to_string(), Arc::new(Rec::default()));
        let reg = Arc::new(FakeRegistry {
            backends: [
                ("codex".to_string(), mk("DRAFT_OUT")),
                ("claude".to_string(), mk("REFINED")),
            ]
            .into(),
        });
        let refine_rec = reg.backends.get("claude").unwrap().1.clone();
        let ex = WorkflowExecutor::new(reg);
        let _ = ex
            .run(graph, "DIFF".into(), "r".into(), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;
        let p = &refine_rec.prompts.lock().unwrap()[0];
        assert!(
            p.contains("DRAFT_OUT") && p.contains("DIFF"),
            "refine node must see the draft via {{draft}} AND the original via {{input}}: {p}"
        );
    }

    #[tokio::test]
    async fn fan_in_synth_receives_both_reviews_and_input() {
        let mk = |reply: &str| (reply.to_string(), Arc::new(Rec::default()));
        let reg = Arc::new(FakeRegistry {
            backends: [
                ("codex".to_string(), mk("CODEX_REVIEW")),
                ("claude".to_string(), mk("CLAUDE_REVIEW")),
                ("synth".to_string(), mk("FINAL")),
            ]
            .into(),
        });
        let synth_rec = reg.backends.get("synth").unwrap().1.clone();
        let ex = WorkflowExecutor::new(reg);
        let evs: Vec<_> = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            ex.run(
                review_graph(),
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
            )
            .collect(),
        )
        .await
        .expect("an exhausted FuturesUnordered terminates");
        let order = evs
            .iter()
            .map(|event| match event.as_ref().unwrap() {
                WorkflowEvent::NodeStarted { node, .. } => format!("start:{}", node.as_str()),
                WorkflowEvent::NodeFinished { node, .. } => format!("finish:{}", node.as_str()),
                WorkflowEvent::CleanupObserved { .. } => "cleanup".into(),
                WorkflowEvent::Terminal { .. } => "terminal".into(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            order.join("|"),
            "start:codex|start:claude|finish:claude|finish:codex|start:synth|finish:synth|cleanup|terminal"
        );
        let last = evs.last().unwrap().as_ref().unwrap();
        assert!(
            matches!(last, WorkflowEvent::Terminal { outcome: WorkflowOutcome::Completed, output } if output == "FINAL")
        );
        let p = &synth_rec.prompts.lock().unwrap()[0];
        assert!(
            p.contains("CODEX_REVIEW") && p.contains("CLAUDE_REVIEW") && p.contains("DIFF"),
            "synth got both reviews + {{input}}: {p}"
        );
    }

    #[tokio::test]
    async fn enabled_harvest_requires_retaining_audit_store_before_node_start() {
        let rec = Arc::new(Rec::default());
        let reg = Arc::new(FakeRegistry {
            backends: [(
                "codex".to_string(),
                ("SHOULD_NOT_RUN".to_string(), rec.clone()),
            )]
            .into(),
        });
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
                harvest_sanitization: Some(HarvestSanitizationMode::AttestedPrefixV1),
            }],
            panel: None,
            controls: None,
        });
        let ex = WorkflowExecutor::new(reg);
        let evs: Vec<_> = ex
            .run(graph, "DIFF".into(), "r".into(), CancellationToken::new())
            .collect()
            .await;

        assert!(matches!(
            &evs[0],
            Err(BridgeError::ConfigInvalid { reason })
                if reason.contains("no retaining harvest audit store")
        ));
        assert!(rec.prompts.lock().unwrap().is_empty());
    }

    struct FailingHarvestAuditStore;

    #[async_trait::async_trait]
    impl bridge_core::harvest::HarvestAuditStore for FailingHarvestAuditStore {
        async fn commit_bundle(
            &self,
            _raw: bridge_core::harvest::HarvestRawRecordV1,
            _decision: bridge_core::harvest::HarvestSanitizationDecisionV1,
        ) -> Result<
            bridge_core::harvest::HarvestAuditCommit,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            Err(bridge_core::harvest::HarvestAuditStoreError::Persistence(
                Box::new(std::io::Error::other("intentional harvest audit failure")),
            ))
        }

        async fn get_by_audit_id(
            &self,
            _audit_id: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            Ok(None)
        }

        async fn get_by_attempt_key(
            &self,
            _run_id: &str,
            _node_id: &str,
            _attempt_id: u32,
            _turn_id: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            Ok(None)
        }

        async fn list_by_task_id(
            &self,
            _task_id: &str,
            _after_audit_id: Option<&str>,
            _limit: u32,
        ) -> Result<
            Vec<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn harvest_audit_failure_releases_no_node_finished_or_fanin() {
        let root_rec = Arc::new(Rec::default());
        let synth_rec = Arc::new(Rec::default());
        let reg = Arc::new(FakeRegistry {
            backends: [
                (
                    "codex".to_string(),
                    ("RAW_BODY".to_string(), root_rec.clone()),
                ),
                (
                    "synth".to_string(),
                    ("SHOULD_NOT_RUN".to_string(), synth_rec.clone()),
                ),
            ]
            .into(),
        });
        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("w").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("root").unwrap(),
                    agent: AgentId::parse("codex").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: Some(HarvestSanitizationMode::AttestedPrefixV1),
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("synth").unwrap(),
                    agent: AgentId::parse("synth").unwrap(),
                    prompt_template: "{{root}}".into(),
                    inputs: vec![NodeId::parse("root").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let ctx = WorkflowRunContext {
            task_id: Some(bridge_core::ids::TaskId::parse("task-harvest-fail").unwrap()),
            harvest_audit_store: Arc::new(FailingHarvestAuditStore),
            ..WorkflowRunContext::default()
        };
        let ex = WorkflowExecutor::new(reg);
        let evs: Vec<_> = ex
            .run_with_context(
                graph,
                "DIFF".into(),
                "run-harvest-fail".into(),
                CancellationToken::new(),
                ctx,
            )
            .collect()
            .await;

        assert!(evs
            .iter()
            .any(|event| matches!(event, Err(BridgeError::HarvestAuditPersistFailed { .. }))));
        assert!(
            evs.iter()
                .all(|event| !matches!(event, Ok(WorkflowEvent::NodeFinished { .. }))),
            "audit failure must not release NodeFinished: {evs:?}"
        );
        assert!(
            synth_rec.prompts.lock().unwrap().is_empty(),
            "audit failure must not release root output into fan-in"
        );
        assert_eq!(
            root_rec.prompts.lock().unwrap().clone(),
            vec!["DIFF".to_string()]
        );
    }

    #[derive(Default)]
    struct CountingNonRetainingHarvestStore {
        commits: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl bridge_core::harvest::HarvestAuditStore for CountingNonRetainingHarvestStore {
        fn retains_audit_records(&self) -> bool {
            false
        }

        async fn commit_bundle(
            &self,
            _raw: bridge_core::harvest::HarvestRawRecordV1,
            _decision: bridge_core::harvest::HarvestSanitizationDecisionV1,
        ) -> Result<
            bridge_core::harvest::HarvestAuditCommit,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            self.commits.fetch_add(1, Ordering::SeqCst);
            Ok(bridge_core::harvest::HarvestAuditCommit::Inserted)
        }

        async fn get_by_audit_id(
            &self,
            _audit_id: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            Ok(None)
        }

        async fn get_by_attempt_key(
            &self,
            _run_id: &str,
            _node_id: &str,
            _attempt_id: u32,
            _turn_id: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            Ok(None)
        }

        async fn list_by_task_id(
            &self,
            _task_id: &str,
            _after_audit_id: Option<&str>,
            _limit: u32,
        ) -> Result<
            Vec<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            Ok(Vec::new())
        }
    }

    fn retaining_memory_audit_store() -> Arc<dyn bridge_core::harvest::HarvestAuditStore> {
        let task_store: Arc<dyn bridge_core::task_store::TaskStore> =
            Arc::new(bridge_core::task_store::MemoryTaskStore::default());
        Arc::new(bridge_core::task_store::TaskStoreHarvestAuditStore::new(
            task_store,
        ))
    }

    fn two_node_graph(
        root_mode: Option<HarvestSanitizationMode>,
        synth_mode: Option<HarvestSanitizationMode>,
    ) -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("w").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("root").unwrap(),
                    agent: AgentId::parse("codex").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: root_mode,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("synth").unwrap(),
                    agent: AgentId::parse("synth").unwrap(),
                    prompt_template: "{{root}}".into(),
                    inputs: vec![NodeId::parse("root").unwrap()],
                    retry: None,
                    harvest_sanitization: synth_mode,
                },
            ],
            panel: None,
            controls: None,
        })
    }

    fn two_node_registry() -> Arc<FakeRegistry> {
        Arc::new(FakeRegistry {
            backends: [
                (
                    "codex".to_string(),
                    ("ROOT_OUT".to_string(), Arc::new(Rec::default())),
                ),
                (
                    "synth".to_string(),
                    ("SYNTH_OUT".to_string(), Arc::new(Rec::default())),
                ),
            ]
            .into(),
        })
    }

    /// §18-7 Off-mode audit exemption (MAJOR 3): a workflow with zero enabled
    /// nodes commits nothing to the audit store — no KeptOff rows minted and
    /// discarded — and succeeds both with a retaining store (which must stay
    /// empty) and with the noop store.
    #[tokio::test]
    async fn all_off_workflow_is_audit_exempt_and_emits_no_rows() {
        let audit_store = retaining_memory_audit_store();
        let ctx = WorkflowRunContext {
            task_id: Some(bridge_core::ids::TaskId::parse("task-alloff").unwrap()),
            harvest_audit_store: audit_store.clone(),
            ..WorkflowRunContext::default()
        };
        let ex = WorkflowExecutor::new(two_node_registry());
        let evs: Vec<_> = ex
            .run_with_context(
                two_node_graph(None, Some(HarvestSanitizationMode::Off)),
                "DIFF".into(),
                "run-alloff".into(),
                CancellationToken::new(),
                ctx,
            )
            .collect()
            .await;
        let last = evs.last().unwrap().as_ref().unwrap();
        assert!(
            matches!(last, WorkflowEvent::Terminal { outcome: WorkflowOutcome::Completed, output } if output == "SYNTH_OUT"),
            "all-Off workflow must complete, got {last:?}"
        );
        let rows = bridge_core::harvest::HarvestAuditStore::list_by_task_id(
            audit_store.as_ref(),
            "task-alloff",
            None,
            10,
        )
        .await
        .unwrap();
        assert!(
            rows.is_empty(),
            "all-Off workflow must produce no durable audit rows, got {}",
            rows.len()
        );

        // The same all-Off workflow also succeeds on a non-retaining store:
        // no commit is attempted, so nothing is silently discarded. This counted
        // variant discriminates the production Noop path from a pre-fix
        // mint-and-discard KeptOff bundle.
        let counted_store = Arc::new(CountingNonRetainingHarvestStore::default());
        let ex = WorkflowExecutor::new(two_node_registry());
        let evs: Vec<_> = ex
            .run_with_context(
                two_node_graph(None, None),
                "DIFF".into(),
                "run-alloff-noop".into(),
                CancellationToken::new(),
                WorkflowRunContext {
                    harvest_audit_store: counted_store.clone(),
                    ..WorkflowRunContext::default()
                },
            )
            .collect()
            .await;
        assert!(matches!(
            evs.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                ..
            }
        ));
        assert_eq!(
            counted_store.commits.load(Ordering::SeqCst),
            0,
            "all-Off workflow must not commit KeptOff bundles to a non-retaining store"
        );
    }

    /// §18-4/§18-7 (MAJOR 3) + MAJOR 4 audit distinction: when at least one
    /// runnable node enables the feature, BOTH the enabled and the Off node's
    /// completions commit durable bundles — the Off node as `kept_off`, the
    /// enabled-but-incapable node as `kept_no_attestation` with the distinct
    /// `backend_declared_incapable` reason (never `sanitization_not_requested`
    /// and never silently mistaken for Off).
    ///
    /// A non-retaining-store variant cannot exercise this mixed graph: the enabled
    /// runnable node makes audit durability required for the whole invocation, so
    /// the executor fails before either node runs. The all-Off counted-store test
    /// above covers the only non-retaining path that may legitimately execute and
    /// proves Off completions do not mint discarded KeptOff bundles there.
    #[tokio::test]
    async fn mixed_workflow_audits_both_enabled_and_off_completions() {
        let audit_store = retaining_memory_audit_store();
        let ctx = WorkflowRunContext {
            task_id: Some(bridge_core::ids::TaskId::parse("task-mixed").unwrap()),
            harvest_audit_store: audit_store.clone(),
            ..WorkflowRunContext::default()
        };
        let ex = WorkflowExecutor::new(two_node_registry());
        let evs: Vec<_> = ex
            .run_with_context(
                two_node_graph(Some(HarvestSanitizationMode::AttestedPrefixV1), None),
                "DIFF".into(),
                "run-mixed".into(),
                CancellationToken::new(),
                ctx,
            )
            .collect()
            .await;
        assert!(matches!(
            evs.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                ..
            }
        ));

        let rows = bridge_core::harvest::HarvestAuditStore::list_by_task_id(
            audit_store.as_ref(),
            "task-mixed",
            None,
            10,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 2, "both completions must be audited");
        let by_node = |node: &str| {
            rows.iter()
                .find(|bundle| bundle.raw.node_id == node)
                .unwrap_or_else(|| panic!("bundle for {node}"))
        };
        let enabled = by_node("root");
        assert_eq!(
            enabled.decision.mode,
            HarvestSanitizationMode::AttestedPrefixV1
        );
        assert_eq!(
            enabled.decision.decision,
            bridge_core::harvest::HarvestDecision::KeptNoAttestation
        );
        assert_eq!(
            enabled.decision.reason.as_deref(),
            Some("backend_declared_incapable"),
            "enabled-but-incapable must carry its distinct reason code"
        );
        let off = by_node("synth");
        assert_eq!(off.decision.mode, HarvestSanitizationMode::Off);
        assert_eq!(
            off.decision.decision,
            bridge_core::harvest::HarvestDecision::KeptOff
        );
        assert_eq!(off.decision.reason, None);
    }

    /// MINOR 7 (verified per the MAJOR 3 adjudication): a fully-seeded resume
    /// runs zero nodes, so even a graph with enabled nodes needs no audit
    /// durability — the noop-store guard must not fire and the resume must
    /// complete from the seed.
    #[tokio::test]
    async fn fully_seeded_resume_with_enabled_node_passes_noop_store_guard() {
        let seed: HashMap<String, (String, bool, Option<UsageSnapshot>)> = [
            ("root".to_string(), ("SEEDED_ROOT".to_string(), true, None)),
            (
                "synth".to_string(),
                ("SEEDED_SYNTH".to_string(), true, None),
            ),
        ]
        .into();
        let reg = two_node_registry();
        let root_rec = reg.backends.get("codex").unwrap().1.clone();
        let synth_rec = reg.backends.get("synth").unwrap().1.clone();
        let ex = WorkflowExecutor::new(reg);
        let evs: Vec<_> = ex
            .run_from_with_context(
                two_node_graph(Some(HarvestSanitizationMode::AttestedPrefixV1), None),
                "DIFF".into(),
                "resume-full".into(),
                CancellationToken::new(),
                seed,
                WorkflowRunContext::default(),
            )
            .collect()
            .await;
        assert!(
            !evs.iter().any(|event| matches!(
                event,
                Err(BridgeError::ConfigInvalid { reason })
                    if reason.contains("no retaining harvest audit store")
            )),
            "fully-seeded resume must not trip the noop-store guard: {evs:?}"
        );
        let last = evs.last().unwrap().as_ref().unwrap();
        assert!(
            matches!(last, WorkflowEvent::Terminal { outcome: WorkflowOutcome::Completed, output } if output == "SEEDED_SYNTH"),
            "resume must complete from the seed, got {last:?}"
        );
        assert!(root_rec.prompts.lock().unwrap().is_empty());
        assert!(synth_rec.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn enabled_harvest_cuts_two_fan_in_inputs_before_synth_render() {
        fn fixture_sha256(body: &str) -> [u8; 32] {
            match body {
                "process-a\nalpha" => [
                    92, 114, 212, 225, 97, 190, 129, 251, 240, 113, 14, 174, 183, 110, 27, 21, 249,
                    101, 252, 239, 17, 71, 115, 27, 47, 24, 163, 41, 226, 183, 144, 175,
                ],
                "process-b\nbeta" => [
                    240, 166, 40, 223, 12, 152, 188, 43, 168, 170, 32, 54, 148, 141, 7, 139, 161,
                    32, 99, 48, 12, 190, 101, 74, 8, 154, 227, 100, 66, 158, 235, 190,
                ],
                other => panic!("unexpected fixture body for sha256: {other}"),
            }
        }

        fn attested(
            producer_id: &str,
            turn_id: &str,
            body: &str,
            prefix_len: usize,
        ) -> bridge_core::attestation::PrefixAttestationStatus {
            bridge_core::attestation::PrefixAttestationStatus::AttestedV1(
                bridge_core::attestation::AttestedPrefixV1 {
                    issuer_id: bridge_core::attestation::ATTESTED_PREFIX_ISSUER_V1.to_string(),
                    producer_id: producer_id.to_string(),
                    turn_id: turn_id.to_string(),
                    body_len_bytes: body.len() as u64,
                    body_sha256: fixture_sha256(body),
                    process_prefix_bytes: prefix_len as u64,
                },
            )
        }

        #[derive(Default)]
        struct AttestedFanInBackend {
            turns: Mutex<std::collections::HashMap<String, bridge_core::permission::TurnMeta>>,
            synth_prompts: Mutex<Vec<String>>,
        }

        #[async_trait::async_trait]
        impl AgentBackend for AttestedFanInBackend {
            async fn prompt(
                &self,
                session: &SessionId,
                parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                let prompt: String = parts.iter().map(|part| part.text.as_str()).collect();
                let meta = self
                    .turns
                    .lock()
                    .unwrap()
                    .remove(session.as_str())
                    .ok_or(BridgeError::StoreFailure)?;
                let (producer_id, body, prefix_len) = if prompt.contains("root-a") {
                    ("a", "process-a\nalpha", "process-a\n".len())
                } else if prompt.contains("root-b") {
                    ("b", "process-b\nbeta", "process-b\n".len())
                } else {
                    self.synth_prompts.lock().unwrap().push(prompt);
                    ("synth", "FINAL", 0)
                };
                let prefix_attestation = if producer_id == "synth" {
                    Default::default()
                } else {
                    attested(producer_id, meta.turn_id.as_str(), body, prefix_len)
                };
                Ok(Box::pin(tokio_stream::iter(vec![
                    Ok(Update::Text(body.to_string())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation,
                    }),
                ])))
            }

            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }

            fn prefix_attestation_capability(
                &self,
            ) -> bridge_core::attestation::PrefixAttestationCapability {
                bridge_core::attestation::PrefixAttestationCapability::codex_commit_marker_v1()
            }

            async fn configure_turn(
                &self,
                session: &SessionId,
                meta: bridge_core::permission::TurnMeta,
            ) {
                self.turns
                    .lock()
                    .unwrap()
                    .insert(session.as_str().to_string(), meta);
            }
        }

        let backend = Arc::new(AttestedFanInBackend::default());
        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("w").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "root-a {{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: Some(HarvestSanitizationMode::AttestedPrefixV1),
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "root-b {{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: Some(HarvestSanitizationMode::AttestedPrefixV1),
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("synth").unwrap(),
                    agent: AgentId::parse("synth").unwrap(),
                    prompt_template: "{{a}}|{{b}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap(), NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let audit_store = Arc::new(bridge_core::task_store::MemoryTaskStore::with_clock(
            Arc::new(|| 100),
        ));
        let ctx = WorkflowRunContext {
            task_id: Some(bridge_core::ids::TaskId::parse("task-harvest-fanin").unwrap()),
            harvest_audit_store: audit_store.clone(),
            ..WorkflowRunContext::default()
        };
        let ex = WorkflowExecutor::new(Arc::new(SingleBackendRegistry {
            backend: backend.clone(),
        }));
        let evs: Vec<_> = ex
            .run_with_context(
                graph,
                "DIFF".into(),
                "run-harvest-fanin".into(),
                CancellationToken::new(),
                ctx,
            )
            .collect()
            .await;
        for event in &evs {
            if let Err(error) = event {
                panic!("workflow failed unexpectedly: {error:?}");
            }
        }
        assert!(matches!(
            evs.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                output,
            } if output == "FINAL"
        ));
        assert_eq!(
            backend.synth_prompts.lock().unwrap().clone(),
            vec!["alpha|beta".to_string()]
        );

        let bundles = bridge_core::harvest::HarvestAuditStore::list_by_task_id(
            audit_store.as_ref(),
            "task-harvest-fanin",
            None,
            10,
        )
        .await
        .unwrap();
        let mut cut_nodes = bundles
            .iter()
            .filter(|bundle| {
                bundle.decision.decision == bridge_core::harvest::HarvestDecision::CutAttested
            })
            .map(|bundle| {
                (
                    bundle.raw.node_id.as_str(),
                    bundle.raw.raw_body.as_str(),
                    bundle.decision.cut_byte_offset,
                    bundle.decision.effective_len_bytes,
                )
            })
            .collect::<Vec<_>>();
        cut_nodes.sort_by_key(|(node, ..)| *node);
        assert_eq!(
            cut_nodes,
            vec![
                ("a", "process-a\nalpha", Some("process-a\n".len() as u64), 5),
                ("b", "process-b\nbeta", Some("process-b\n".len() as u64), 4),
            ]
        );
    }

    #[tokio::test]
    async fn fan_out_runs_concurrently() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Barrier;
        // Both fan-out legs must ENTER prompt() before either replies → only possible if run in parallel.
        struct BarrierBackend {
            reply: String,
            barrier: Arc<Barrier>,
        }
        #[async_trait::async_trait]
        impl AgentBackend for BarrierBackend {
            async fn prompt(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                self.barrier.wait().await; // deadlocks unless the other leg also reaches here
                Ok(Box::pin(tokio_stream::iter(vec![
                    Ok(Update::Text(self.reply.clone())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])))
            }
            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }
        // BReg hands out BarrierBackend only for the first 2 resolves (the fan-out nodes);
        // node `t` (the terminal, resolved 3rd) gets a plain non-blocking backend so it
        // doesn't deadlock on a single-party wait.
        struct BReg {
            barrier: Arc<Barrier>,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl AgentRegistry for BReg {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let backend: Arc<dyn bridge_core::ports::AgentBackend> = if n < 2 {
                    Arc::new(BarrierBackend {
                        reply: id.as_str().to_uppercase(),
                        barrier: self.barrier.clone(),
                    })
                } else {
                    Arc::new(FakeBackend {
                        reply: id.as_str().to_uppercase(),
                        rec: Arc::new(Rec::default()),
                    })
                };
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend,
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("a").unwrap()
            }
            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }
        // two-node graph: a, b both inputs=[] (fan-out), plus a terminal t depending on both.
        let g = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("g").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("t").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{a}}{{b}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap(), NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let reg = Arc::new(BReg {
            barrier: Arc::new(Barrier::new(2)),
            calls: Arc::new(AtomicUsize::new(0)),
        }); // a + b must rendezvous
        let ex = WorkflowExecutor::new(reg);
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            ex.run(g, "x".into(), "r".into(), CancellationToken::new())
                .collect::<Vec<_>>(),
        )
        .await;
        assert!(
            res.is_ok(),
            "fan-out legs ran concurrently (no deadlock/timeout)"
        );
    }

    #[tokio::test]
    async fn pipeline_threads_output_to_input() {
        // a -> b -> c ; b sees a's output, c sees b's.
        let mk = |reply: &str| (reply.to_string(), Arc::new(Rec::default()));
        let reg = Arc::new(FakeRegistry {
            backends: [
                ("a".to_string(), mk("AOUT")),
                ("b".to_string(), mk("BOUT")),
                ("c".to_string(), mk("COUT")),
            ]
            .into(),
        });
        let b_rec = reg.backends.get("b").unwrap().1.clone();
        let c_rec = reg.backends.get("c").unwrap().1.clone();
        let g = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("p").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "got {{a}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("c").unwrap(),
                    agent: AgentId::parse("c").unwrap(),
                    prompt_template: "got {{b}}".into(),
                    inputs: vec![NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let ex = WorkflowExecutor::new(reg);
        let _ = ex
            .run(g, "x".into(), "r".into(), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(b_rec.prompts.lock().unwrap()[0], "got AOUT");
        assert_eq!(c_rec.prompts.lock().unwrap()[0], "got BOUT");
    }

    #[tokio::test]
    async fn failed_fan_out_leg_marker_reaches_synth_and_run_completes() {
        // No "codex" backend registered → the codex node's resolve fails → error marker;
        // claude + synth still run (graceful degradation).
        let reg = Arc::new(FakeRegistry {
            backends: [
                (
                    "claude".to_string(),
                    ("CLAUDE_REVIEW".to_string(), Arc::new(Rec::default())),
                ),
                (
                    "synth".to_string(),
                    ("FINAL".to_string(), Arc::new(Rec::default())),
                ),
                // NOTE: no "codex" → resolve fails for the codex node
            ]
            .into(),
        });
        let synth_rec = reg.backends.get("synth").unwrap().1.clone();
        let ex = WorkflowExecutor::new(reg);
        let evs: Vec<_> = ex
            .run(
                review_graph(),
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
            )
            .collect::<Vec<_>>()
            .await;
        // run COMPLETES (terminal synth ok) — graceful degradation
        assert!(matches!(
            evs.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                ..
            }
        ));
        // a NodeFinished{ok:false} was emitted for codex
        assert!(evs.iter().any(|e| matches!(e.as_ref().unwrap(),
            WorkflowEvent::NodeFinished { node, ok: false, .. } if node.as_str() == "codex")));
        // the EXACT failure marker reached synth's prompt
        let p = &synth_rec.prompts.lock().unwrap()[0];
        assert!(
            p.contains("[node codex failed:"),
            "marker reached synth: {p}"
        );
    }

    #[tokio::test]
    async fn panel_degrades_failed_member_usage_is_n_a() {
        // No "member_a" backend registered → its node fails (error marker, usage None);
        // member_b + synth still run, synth's costs table shows member_a as n/a.
        let mk = |reply: &str| (reply.to_string(), Arc::new(Rec::default()));
        let reg = Arc::new(FakeRegistry {
            backends: [
                ("member_b".to_string(), mk("B_ANALYSIS")),
                ("synth".to_string(), mk("PANEL")),
            ]
            .into(),
        });
        let synth_rec = reg.backends.get("synth").unwrap().1.clone();
        let g = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("panel").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("member_a").unwrap(),
                    agent: AgentId::parse("member_a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("member_b").unwrap(),
                    agent: AgentId::parse("member_b").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("synth").unwrap(),
                    agent: AgentId::parse("synth").unwrap(),
                    prompt_template: "{{member_b}}\n{{workflow.costs}}".into(),
                    inputs: vec![
                        NodeId::parse("member_a").unwrap(),
                        NodeId::parse("member_b").unwrap(),
                    ],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let evs: Vec<_> = WorkflowExecutor::new(reg)
            .run(g, "DIFF".into(), "r".into(), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;

        assert!(matches!(
            evs.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                ..
            }
        ));
        let p = &synth_rec.prompts.lock().unwrap()[0];
        assert!(
            p.contains("| member_a | n/a | n/a | n/a | n/a |"),
            "failed member usage row must be n/a: {p}"
        );
    }

    #[tokio::test]
    async fn cancel_calls_backend_cancel_and_ends_canceled() {
        // A backend whose prompt() stream NEVER yields Done (pending) → only the cancel path ends it.
        struct Pending {
            rec: Arc<Rec>,
        }
        #[async_trait::async_trait]
        impl AgentBackend for Pending {
            async fn prompt(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                Ok(Box::pin(futures::stream::pending())) // never yields
            }
            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                *self.rec.cancels.lock().unwrap() += 1;
                Ok(())
            }
        }
        let rec = Arc::new(Rec::default());
        struct PReg {
            rec: Arc<Rec>,
        }
        #[async_trait::async_trait]
        impl AgentRegistry for PReg {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: Arc::new(Pending {
                        rec: self.rec.clone(),
                    }),
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("a").unwrap()
            }
            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }
        let token = CancellationToken::new();
        let reg = Arc::new(PReg { rec: rec.clone() });
        let ex = WorkflowExecutor::new(reg);
        let t2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            t2.cancel();
        });
        let evs: Vec<_> = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            ex.run(one_node_graph(), "x".into(), "r".into(), token)
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        assert!(matches!(
            evs.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Canceled,
                ..
            }
        ));
        assert_eq!(
            *rec.cancels.lock().unwrap(),
            1,
            "backend.cancel was called for the in-flight node"
        );
    }

    #[tokio::test]
    async fn cancel_drains_inflight() {
        // TWO fan-out legs, both genuinely in-flight (their prompt stream is pending),
        // when the token fires. Each leg's run_node cancel branch must run
        // backend.cancel() AND forget_session() — proving the FuturesUnordered drains
        // (not `break`s) after the first post-cancel completion. A `break` would drop
        // the second leg's future mid-cleanup → its counter never reaches 2.
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        // Shared observability: cleanups counts cancel()+forget_session() calls;
        // entered counts prompt() entries; both_in_flight wakes the driver once
        // both legs have parked on their pending stream.
        struct Shared {
            cleanups: AtomicUsize,
            entered: AtomicUsize,
            both_in_flight: Notify,
        }
        struct CancelObservingBackend {
            shared: Arc<Shared>,
        }
        #[async_trait::async_trait]
        impl AgentBackend for CancelObservingBackend {
            async fn prompt(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                // Mark this leg as in-flight; once both legs are here, wake the driver.
                if self.shared.entered.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                    self.shared.both_in_flight.notify_one();
                }
                // Pending stream → the node parks in run_node's select! until cancel.
                Ok(Box::pin(futures::stream::pending()))
            }
            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                self.shared.cleanups.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn forget_session(&self, _s: &SessionId) {
                self.shared.cleanups.fetch_add(1, Ordering::SeqCst);
            }
        }
        struct CReg {
            shared: Arc<Shared>,
        }
        #[async_trait::async_trait]
        impl AgentRegistry for CReg {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: Arc::new(CancelObservingBackend {
                        shared: self.shared.clone(),
                    }),
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("a").unwrap()
            }
            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }
        // Two fan-out legs (a, b — no inputs) + terminal t depending on both. Cancel
        // fires while a and b are in-flight, so t is never scheduled.
        let g = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("g").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("t").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{a}}{{b}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap(), NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let shared = Arc::new(Shared {
            cleanups: AtomicUsize::new(0),
            entered: AtomicUsize::new(0),
            both_in_flight: Notify::new(),
        });
        let reg = Arc::new(CReg {
            shared: shared.clone(),
        });
        let ex = WorkflowExecutor::new(reg);
        let token = CancellationToken::new();

        // Wait for both legs to be in-flight, then cancel.
        let t2 = token.clone();
        let s2 = shared.clone();
        tokio::spawn(async move {
            // notify_one before any waiter is dropped; re-check the counter to avoid races.
            if s2.entered.load(Ordering::SeqCst) < 2 {
                s2.both_in_flight.notified().await;
            }
            t2.cancel();
        });

        let evs: Vec<_> = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            ex.run(g, "x".into(), "r".into(), token).collect::<Vec<_>>(),
        )
        .await
        .expect("drain must complete after cancel (a `break` would also finish, but leak cleanup)");

        assert!(matches!(
            evs.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Canceled,
                ..
            }
        ));
        // BOTH legs must have run cancel()+forget_session() = 4 total cleanup calls.
        // A `break` after the first post-cancel completion drops the second leg's
        // future, aborting its cleanup → count would be 2, not 4.
        assert_eq!(
            shared.cleanups.load(Ordering::SeqCst),
            4,
            "both in-flight legs must run cancel()+forget_session() (drain, not break)"
        );
    }

    #[tokio::test]
    async fn run_node_error_cancels_and_drains_inflight_sibling_before_yielding() {
        // Issue #195 regression: parallel nodes `a` and `b` run together. `a` configures
        // a legacy worktree/session and parks in `prompt()`. Then `b`'s `run_node` returns
        // `Err(StoreFailure)` during accounting admission. The scheduler must cancel and
        // drain `a` through `cancel` + `forget_session` (legacy worktree cleanup) BEFORE
        // settling workflow checkouts and BEFORE yielding `Err(StoreFailure)` to the stream
        // consumer.
        use bridge_core::accounting::{AccountingV1, UsageAttemptV1};
        use bridge_core::harvest::{
            HarvestAuditBundleV1, HarvestAuditCommit, HarvestAuditStore, HarvestAuditStoreError,
            HarvestRawRecordV1, HarvestSanitizationDecisionV1,
        };
        use bridge_core::ids::{AttemptIdentity, TaskId};
        use bridge_core::task_store::{
            ResumeClaim, TaskProgressSnapshot, TaskRecord, TaskRecordStatus, TaskStore,
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Notify;

        struct Shared {
            events: std::sync::Mutex<Vec<String>>,
            a_in_prompt: AtomicBool,
            a_ready: Notify,
        }

        struct SiblingCleanupBackend {
            shared: Arc<Shared>,
        }

        #[async_trait::async_trait]
        impl AgentBackend for SiblingCleanupBackend {
            async fn configure_session(
                &self,
                session: &SessionId,
                _spec: &SessionSpec,
            ) -> Result<(), BridgeError> {
                self.shared
                    .events
                    .lock()
                    .unwrap()
                    .push(format!("configure:{}", session.as_str()));
                Ok(())
            }
            async fn prompt(
                &self,
                session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
                if session.as_str().contains("-a-") {
                    self.shared.a_in_prompt.store(true, Ordering::SeqCst);
                    self.shared.a_ready.notify_waiters();
                    return Ok(Box::pin(futures::stream::pending()));
                }
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("ok".into())),
                    Ok(Update::done("end_turn")),
                ])))
            }
            async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
                self.shared
                    .events
                    .lock()
                    .unwrap()
                    .push(format!("cancel:{}", session.as_str()));
                Ok(())
            }
            async fn forget_session(&self, session: &SessionId) {
                self.shared
                    .events
                    .lock()
                    .unwrap()
                    .push(format!("forget:{}", session.as_str()));
            }
            async fn settle_workflow_checkout_v1(
                &self,
                session: &SessionId,
                _outcome: WorkflowCheckoutOutcomeV1,
            ) -> CheckoutSettlementV1 {
                self.shared
                    .events
                    .lock()
                    .unwrap()
                    .push(format!("settle:{}", session.as_str()));
                CheckoutSettlementV1::NoCheckoutUnderCustody
            }
        }

        struct SiblingRegistry {
            backend: Arc<SiblingCleanupBackend>,
        }

        #[async_trait::async_trait]
        impl AgentRegistry for SiblingRegistry {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: self.backend.clone(),
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("a").unwrap()
            }
            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }

        struct FailNodeBStore {
            shared: Arc<Shared>,
        }

        #[async_trait::async_trait]
        impl HarvestAuditStore for FailNodeBStore {
            async fn commit_bundle(
                &self,
                _: HarvestRawRecordV1,
                _: HarvestSanitizationDecisionV1,
            ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
                unreachable!()
            }
            async fn get_by_audit_id(
                &self,
                _: &str,
            ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                unreachable!()
            }
            async fn get_by_attempt_key(
                &self,
                _: &str,
                _: &str,
                _: u32,
                _: &str,
            ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                unreachable!()
            }
            async fn list_by_task_id(
                &self,
                _: &str,
                _: Option<&str>,
                _: u32,
            ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                unreachable!()
            }
        }

        #[async_trait::async_trait]
        impl TaskStore for FailNodeBStore {
            async fn start_usage_attempt_v1(
                &self,
                row: &UsageAttemptV1,
            ) -> Result<(), BridgeError> {
                if row.attribution.node.as_deref() == Some("b") {
                    if !self.shared.a_in_prompt.load(Ordering::SeqCst) {
                        self.shared.a_ready.notified().await;
                    }
                    return Err(BridgeError::StoreFailure);
                }
                Ok(())
            }
            async fn update_usage_attempt_v1(
                &self,
                _: &str,
                _: bool,
                _: Option<UsageSnapshot>,
                _: bool,
            ) -> Result<(), BridgeError> {
                Ok(())
            }
            async fn create(&self, _: &TaskRecord) -> Result<(), BridgeError> {
                unreachable!()
            }
            async fn set_terminal(
                &self,
                _: &TaskId,
                _: TaskRecordStatus,
                _: Option<&str>,
                _: Option<&str>,
                _: i64,
            ) -> Result<(), BridgeError> {
                unreachable!()
            }
            async fn get(&self, _: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
                unreachable!()
            }
            async fn list(&self, _: usize) -> Result<Vec<TaskRecord>, BridgeError> {
                unreachable!()
            }
            async fn sweep_interrupted(&self, _: i64) -> Result<u64, BridgeError> {
                unreachable!()
            }
            async fn cancel_if_working(&self, _: &TaskId, _: i64) -> Result<bool, BridgeError> {
                unreachable!()
            }
            async fn put_node_checkpoint(
                &self,
                _: &TaskId,
                _: &NodeId,
                _: &str,
                _: bool,
                _: i64,
            ) -> Result<(), BridgeError> {
                unreachable!()
            }
            async fn node_checkpoints(
                &self,
                _: &TaskId,
            ) -> Result<Vec<(NodeId, String, bool, Option<UsageSnapshot>)>, BridgeError>
            {
                unreachable!()
            }
            async fn claim_resume_attempt(
                &self,
                _: &TaskId,
                _: u32,
                _: i64,
            ) -> Result<ResumeClaim, BridgeError> {
                unreachable!()
            }
            async fn record_node_started(
                &self,
                _: &TaskId,
                _: &NodeId,
                _: &OperationId,
                _: i64,
            ) -> Result<i64, BridgeError> {
                unreachable!()
            }
            async fn put_node_checkpoint_sequenced(
                &self,
                _: &TaskId,
                _: &NodeId,
                _: &OperationId,
                _: &str,
                _: bool,
                _: i64,
                _: Option<&UsageSnapshot>,
            ) -> Result<i64, BridgeError> {
                unreachable!()
            }
            async fn set_terminal_sequenced(
                &self,
                _: &TaskId,
                _: &OperationId,
                _: TaskRecordStatus,
                _: Option<&str>,
                _: Option<&str>,
                _: i64,
            ) -> Result<i64, BridgeError> {
                unreachable!()
            }
            async fn journal_from(
                &self,
                _: &TaskId,
                _: i64,
            ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
                unreachable!()
            }
            async fn progress_snapshot(
                &self,
                _: &TaskId,
            ) -> Result<TaskProgressSnapshot, BridgeError> {
                unreachable!()
            }
            async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
                unreachable!()
            }
        }

        let shared = Arc::new(Shared {
            events: std::sync::Mutex::new(Vec::new()),
            a_in_prompt: AtomicBool::new(false),
            a_ready: Notify::new(),
        });
        let backend = Arc::new(SiblingCleanupBackend {
            shared: shared.clone(),
        });
        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("wf-195").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("t").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{a}}{{b}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap(), NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let accounting = WorkflowAccountingInvocationV1::new(
            AccountingV1::new(Arc::new(FailNodeBStore {
                shared: shared.clone(),
            })),
            AttemptIdentity::initial().unwrap(),
            graph.id.clone(),
        );
        let ctx = WorkflowDiagnosticContext::in_memory(WorkflowRunContext::default())
            .with_accounting(accounting);
        let ex = WorkflowExecutor::new(Arc::new(SiblingRegistry { backend }));
        let mut stream = ex.run_with_diagnostic_context(
            graph,
            "go".into(),
            "run195".into(),
            CancellationToken::new(),
            ctx,
        );

        let mut saw_error = false;
        let mut events_at_error = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(item) = stream.next().await {
                if let Err(err) = item {
                    assert_eq!(err, BridgeError::StoreFailure);
                    saw_error = true;
                    events_at_error = shared.events.lock().unwrap().clone();
                    break;
                }
            }
        })
        .await
        .expect("workflow error drain must complete promptly");

        assert!(saw_error, "expected StoreFailure from node b");
        assert_eq!(
            events_at_error,
            vec![
                "configure:workflow-wf-195-a-run195",
                "cancel:workflow-wf-195-a-run195",
                "forget:workflow-wf-195-a-run195",
                "settle:workflow-wf-195-a-run195",
            ],
            "sibling a must complete cancel + forget_session + settle BEFORE Err is yielded"
        );
    }

    #[tokio::test]
    async fn ready_batch_audit_failure_preserves_sibling_budget_refusal() {
        // Issue #195 follow-up: node `a` completes and fails harvest audit commit while
        // node `b` in the SAME ready batch fails with `BudgetRefused`. Pre-scanning `ready`
        // before fallible completion processing ensures both `BudgetRefused` and the
        // harvest audit error are yielded.
        use bridge_core::attestation::HarvestSanitizationMode;
        use bridge_core::governance::{BudgetRefusalReasonV1, BudgetRefusalV1};
        use bridge_core::harvest::{
            HarvestAuditBundleV1, HarvestAuditCommit, HarvestAuditStore, HarvestAuditStoreError,
            HarvestRawRecordV1, HarvestSanitizationDecisionV1,
        };

        struct FailingAuditStore;
        #[async_trait::async_trait]
        impl HarvestAuditStore for FailingAuditStore {
            fn retains_audit_records(&self) -> bool {
                true
            }
            async fn commit_bundle(
                &self,
                _: HarvestRawRecordV1,
                _: HarvestSanitizationDecisionV1,
            ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
                Err(HarvestAuditStoreError::Persistence(Box::new(
                    std::io::Error::other("forced audit commit failure"),
                )))
            }
            async fn get_by_audit_id(
                &self,
                _: &str,
            ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                Ok(None)
            }
            async fn get_by_attempt_key(
                &self,
                _: &str,
                _: &str,
                _: u32,
                _: &str,
            ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                Ok(None)
            }
            async fn list_by_task_id(
                &self,
                _: &str,
                _: Option<&str>,
                _: u32,
            ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                Ok(vec![])
            }
        }

        // Release both `a` (completing -> audit failure) and `b` (`BudgetRefused`)
        // together so they land in the same `ready` batch (with `a` sorted before `b`).
        struct CoordinatedBackend {
            both_ready: tokio::sync::Barrier,
        }
        #[async_trait::async_trait]
        impl AgentBackend for CoordinatedBackend {
            async fn prompt(
                &self,
                session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
                self.both_ready.wait().await;
                if session.as_str().contains("-b-") {
                    return Err(BridgeError::BudgetRefused {
                        refusal: Box::new(BudgetRefusalV1::new(
                            BudgetRefusalReasonV1::LimitExceeded,
                        )),
                    });
                }
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("done".into())),
                    Ok(Update::done("end_turn")),
                ])))
            }
            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        struct CoordinatedRegistry {
            backend: Arc<CoordinatedBackend>,
        }
        #[async_trait::async_trait]
        impl AgentRegistry for CoordinatedRegistry {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: self.backend.clone(),
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("a").unwrap()
            }
            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }

        let graph = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("wf-audit-budget").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: Some(HarvestSanitizationMode::AttestedPrefixV1),
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("t").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{a}}{{b}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap(), NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let ctx = WorkflowDiagnosticContext::in_memory(WorkflowRunContext {
            harvest_audit_store: Arc::new(FailingAuditStore),
            ..WorkflowRunContext::default()
        });
        let backend = Arc::new(CoordinatedBackend {
            both_ready: tokio::sync::Barrier::new(2),
        });
        let ex = WorkflowExecutor::new(Arc::new(CoordinatedRegistry { backend }));
        let events = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            ex.run_with_diagnostic_context(
                graph,
                "go".into(),
                "run-audit-budget".into(),
                CancellationToken::new(),
                ctx,
            )
            .collect::<Vec<_>>(),
        )
        .await
        .expect("audit+budget workflow must settle promptly");

        let errors: Vec<_> = events.iter().filter_map(|e| e.as_ref().err()).collect();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, BridgeError::BudgetRefused { .. })),
            "sibling BudgetRefused must remain observable when node a fails harvest audit: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| !matches!(e, BridgeError::BudgetRefused { .. })),
            "primary harvest audit failure must also be emitted: {errors:?}"
        );
    }

    #[tokio::test]
    async fn completion_order() {
        // Two parallel nodes: a (fast) + b (slow). Completion-driven scheduling must
        // yield a's NodeFinished BEFORE b's — an ordering join_all did NOT guarantee
        // (join_all yields in ready-batch iteration order regardless of finish time).
        use std::sync::atomic::{AtomicBool, Ordering as AO};
        use tokio::sync::Notify;
        struct TimedBackend {
            reply: String,
            // None → reply immediately; Some(gate) → wait on gate before replying.
            gate: Option<Arc<Notify>>,
            // When `a` starts its prompt, signal the releaser task (None for non-a nodes).
            a_done: Option<(Arc<Notify>, Arc<AtomicBool>)>,
        }
        #[async_trait::async_trait]
        impl AgentBackend for TimedBackend {
            async fn prompt(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                if let Some(g) = &self.gate {
                    g.notified().await; // park until released
                }
                // After returning from prompt(), the stream is a synchronous iter, so
                // run_node for this node will finish as soon as the executor polls it.
                // Signal the releaser that `a` has completed its prompt (and is therefore
                // done, since the iter stream yields synchronously).
                if let Some((notify, flag)) = &self.a_done {
                    flag.store(true, AO::SeqCst);
                    notify.notify_one();
                }
                Ok(Box::pin(tokio_stream::iter(vec![
                    Ok(Update::Text(self.reply.clone())),
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    }),
                ])))
            }
            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }
        let slow_gate = Arc::new(Notify::new());
        let a_done_notify = Arc::new(Notify::new());
        let a_done_flag = Arc::new(AtomicBool::new(false));
        struct TReg {
            slow_gate: Arc<Notify>,
            a_done_notify: Arc<Notify>,
            a_done_flag: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl AgentRegistry for TReg {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                // "b" is the slow leg (gated); "a" gets the a_done signal; "t" is plain.
                let gate = if id.as_str() == "b" {
                    Some(self.slow_gate.clone())
                } else {
                    None
                };
                let a_done = if id.as_str() == "a" {
                    Some((self.a_done_notify.clone(), self.a_done_flag.clone()))
                } else {
                    None
                };
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: Arc::new(TimedBackend {
                        reply: id.as_str().to_uppercase(),
                        gate,
                        a_done,
                    }),
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("a").unwrap()
            }
            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }
        // a, b parallel (no inputs); terminal t depends on both so the run completes.
        let g = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("g").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("t").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{a}}{{b}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap(), NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });
        let reg = Arc::new(TReg {
            slow_gate: slow_gate.clone(),
            a_done_notify: a_done_notify.clone(),
            a_done_flag: a_done_flag.clone(),
        });
        let ex = WorkflowExecutor::new(reg);

        // Release the slow leg only AFTER `a` has signalled completion — causal ordering,
        // no wall-clock dependency. Guard against the notify firing before the waiter
        // starts (mirror the cancel_drains_inflight pattern).
        let g2 = slow_gate.clone();
        tokio::spawn(async move {
            if !a_done_flag.load(AO::SeqCst) {
                a_done_notify.notified().await;
            }
            g2.notify_waiters();
        });

        let evs: Vec<_> = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            ex.run(g, "x".into(), "r".into(), CancellationToken::new())
                .collect::<Vec<_>>(),
        )
        .await
        .expect("run must complete")
        .into_iter()
        .map(|r| r.unwrap())
        .collect();

        // Collect the order of NodeFinished ids for the two parallel legs.
        let finished_order: Vec<&str> = evs
            .iter()
            .filter_map(|e| match e {
                WorkflowEvent::NodeFinished { node, .. }
                    if node.as_str() == "a" || node.as_str() == "b" =>
                {
                    Some(node.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            finished_order,
            vec!["a", "b"],
            "fast leg 'a' must finish before slow leg 'b' (completion-driven order)"
        );
    }

    #[tokio::test]
    async fn cancel_during_slow_prompt_ends_canceled_promptly() {
        struct SlowPrompt {
            rich_recorded: Arc<tokio::sync::Notify>,
        }
        #[async_trait::async_trait]
        impl AgentBackend for SlowPrompt {
            async fn prompt(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                panic!("cold prompt-open owner must use prompt_with_observers")
            }
            async fn prompt_with_observers(
                &self,
                _s: &SessionId,
                _p: Vec<Part>,
                observers: BackendObservers,
            ) -> Result<BackendStream, BridgeError> {
                observers
                    .rich
                    .expect("test supplies a rich sink")
                    .record(bridge_core::orch::OrchEventKind::Plan { entries: vec![] });
                self.rich_recorded.notify_one();
                std::future::pending().await
            }
            async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }
        struct SReg {
            backend: Arc<SlowPrompt>,
        }
        #[async_trait::async_trait]
        impl AgentRegistry for SReg {
            async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(minimal_entry(id)),
                    backend: self.backend.clone(),
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("a").unwrap()
            }
            async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![]
            }
        }
        let token = CancellationToken::new();
        let t2 = token.clone();
        let rich_recorded = Arc::new(tokio::sync::Notify::new());
        let cancel_after_record = rich_recorded.clone();
        tokio::spawn(async move {
            cancel_after_record.notified().await;
            t2.cancel();
        });
        let rich_sink = Arc::new(RecordingRichSink::default());
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(RecordingRichFactory {
                sink: rich_sink.clone(),
            })),
            ..WorkflowRunContext::default()
        };
        let ex = WorkflowExecutor::new(Arc::new(SReg {
            backend: Arc::new(SlowPrompt { rich_recorded }),
        }));
        let evs = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            ex.run_with_context(one_node_graph(), "x".into(), "r".into(), token, context)
                .collect::<Vec<_>>(),
        )
        .await
        .expect("cancel preempts the slow prompt setup");
        assert!(matches!(
            evs.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Canceled,
                ..
            }
        ));
        assert_eq!(rich_sink.events.load(Ordering::SeqCst), 1);
        assert_eq!(rich_sink.flushes.load(Ordering::SeqCst), 1);
    }

    // ── run_from tests ──────────────────────────────────────────────────────

    /// A 3-node fan-in (codex + claude → synth). Seed {codex, claude} as done;
    /// assert only `synth` is actually prompted, run completes, and `synth`'s
    /// prompt contains the seeded outputs.
    #[tokio::test]
    async fn run_from_skips_seeded_runs_rest() {
        let mk = |reply: &str| (reply.to_string(), Arc::new(Rec::default()));
        let reg = Arc::new(FakeRegistry {
            backends: [
                ("codex".to_string(), mk("CODEX_SEEDED_IGNORED")),
                ("claude".to_string(), mk("CLAUDE_SEEDED_IGNORED")),
                ("synth".to_string(), mk("SYNTH_FINAL")),
            ]
            .into(),
        });
        let codex_rec = reg.backends.get("codex").unwrap().1.clone();
        let claude_rec = reg.backends.get("claude").unwrap().1.clone();
        let synth_rec = reg.backends.get("synth").unwrap().1.clone();

        let seed: HashMap<String, (String, bool, Option<UsageSnapshot>)> = [
            ("codex".to_string(), ("OUTA".to_string(), true, None)),
            ("claude".to_string(), ("OUTB".to_string(), true, None)),
        ]
        .into();

        let ex = WorkflowExecutor::new(reg);
        let evs: Vec<_> = ex
            .run_from(
                review_graph(),
                "DIFF".into(),
                "resume1".into(),
                CancellationToken::new(),
                seed,
            )
            .collect::<Vec<_>>()
            .await;

        // Run must complete successfully.
        let last = evs.last().unwrap().as_ref().unwrap();
        assert!(
            matches!(last, WorkflowEvent::Terminal { outcome: WorkflowOutcome::Completed, output } if output == "SYNTH_FINAL"),
            "terminal should be Completed/SYNTH_FINAL, got: {last:?}"
        );

        // codex and claude must NOT have been prompted (they were seeded).
        assert!(
            codex_rec.prompts.lock().unwrap().is_empty(),
            "codex was seeded; its backend must not be prompted"
        );
        assert!(
            claude_rec.prompts.lock().unwrap().is_empty(),
            "claude was seeded; its backend must not be prompted"
        );

        // synth MUST have been prompted exactly once, and its prompt must contain
        // the seeded outputs OUTA and OUTB (passed as template vars).
        let synth_prompts = synth_rec.prompts.lock().unwrap();
        assert_eq!(
            synth_prompts.len(),
            1,
            "synth should be prompted exactly once"
        );
        let p = &synth_prompts[0];
        assert!(
            p.contains("OUTA") && p.contains("OUTB"),
            "synth prompt must contain seeded outputs OUTA and OUTB: {p}"
        );

        // Exactly ONE NodeStarted (synth) and ONE NodeFinished (synth) emitted.
        let started: Vec<_> = evs
            .iter()
            .filter_map(|e| match e.as_ref().unwrap() {
                WorkflowEvent::NodeStarted { node, .. } => Some(node.as_str().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(started, vec!["synth"], "only synth should be started");

        // Exactly ONE NodeFinished (synth) emitted — symmetry with NodeStarted.
        let finished: Vec<_> = evs
            .iter()
            .filter_map(|e| match e.as_ref().unwrap() {
                WorkflowEvent::NodeFinished { node, .. } => Some(node.as_str().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(finished, vec!["synth"], "only synth should be finished");
    }

    #[tokio::test]
    async fn resumed_synth_sees_seeded_member_usage() {
        let mk = |reply: &str| (reply.to_string(), Arc::new(Rec::default()));
        let reg = Arc::new(FakeRegistry {
            backends: [("synth".to_string(), mk("FINAL"))].into(),
        });
        let synth_rec = reg.backends.get("synth").unwrap().1.clone();
        let ex = WorkflowExecutor::new(reg);

        let mut seed: HashMap<String, (String, bool, Option<UsageSnapshot>)> = HashMap::new();
        seed.insert(
            "codex".into(),
            (
                "CODEX_REVIEW".into(),
                true,
                Some(UsageSnapshot {
                    used: Some(15071),
                    size: Some(258400),
                    cost: None,
                    terminal: None,
                    at_ms: 0,
                }),
            ),
        );
        seed.insert("claude".into(), ("CLAUDE_REVIEW".into(), true, None));

        let _ = ex
            .run_from(
                review_graph(),
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
                seed,
            )
            .collect::<Vec<_>>()
            .await;

        let p = &synth_rec.prompts.lock().unwrap()[0];
        assert!(
            p.contains("| codex | 15071 | 258400 |"),
            "resumed synth costs table shows seeded member usage: {p}"
        );
        assert!(
            p.contains("| claude | n/a |"),
            "member with no captured usage -> n/a: {p}"
        );
    }

    /// Seed contains a node id not present in the graph → stream yields ConfigInvalid.
    #[tokio::test]
    async fn run_from_unknown_seed_node_errors() {
        let reg = Arc::new(FakeRegistry {
            backends: [(
                "codex".to_string(),
                ("X".to_string(), Arc::new(Rec::default())),
            )]
            .into(),
        });
        let seed: HashMap<String, (String, bool, Option<UsageSnapshot>)> =
            [("ghost_node".to_string(), ("OUT".to_string(), true, None))].into();

        let ex = WorkflowExecutor::new(reg);
        let evs: Vec<_> = ex
            .run_from(
                one_node_graph(),
                "inp".into(),
                "r".into(),
                CancellationToken::new(),
                seed,
            )
            .collect::<Vec<_>>()
            .await;

        assert_eq!(evs.len(), 1, "should yield exactly one error event");
        let err = evs[0].as_ref().unwrap_err();
        assert!(
            matches!(err, BridgeError::ConfigInvalid { reason } if reason.contains("unknown node")),
            "expected ConfigInvalid about unknown node, got: {err:?}"
        );
    }

    // ── WorkflowRunContext / cwd threading tests ────────────────────────────

    /// Recording backend that captures the `SessionSpec.cwd` from each
    /// `configure_session` call. Used to verify `WorkflowRunContext` is
    /// forwarded to EVERY node.
    #[derive(Default)]
    struct CwdRec {
        cwds: Mutex<Vec<Option<SessionCwd>>>,
    }
    struct CwdCapBackend {
        reply: String,
        rec: Arc<CwdRec>,
    }
    #[async_trait::async_trait]
    impl AgentBackend for CwdCapBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let updates = vec![
                Ok(Update::Text(self.reply.clone())),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ];
            Ok(Box::pin(tokio_stream::iter(updates)))
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn configure_session(
            &self,
            _s: &SessionId,
            spec: &SessionSpec,
        ) -> Result<(), BridgeError> {
            self.rec.cwds.lock().unwrap().push(spec.cwd.clone());
            Ok(())
        }
    }
    struct CwdCapRegistry {
        rec: Arc<CwdRec>,
    }
    #[async_trait::async_trait]
    impl AgentRegistry for CwdCapRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            Ok(Resolved {
                entry: Arc::new(minimal_entry(id)),
                backend: Arc::new(CwdCapBackend {
                    reply: "OK".into(),
                    rec: self.rec.clone(),
                }),
                lease: Box::new(NoopLease),
            })
        }
        fn default_id(&self) -> AgentId {
            AgentId::parse("a").unwrap()
        }
        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }
        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    /// `run_from_with_context` with `session_cwd = Some("/req")` → EVERY node's
    /// `configure_session` receives `spec.cwd == Some("/req")`.
    #[tokio::test]
    async fn run_from_with_context_cwd_set_reaches_every_node() {
        let rec = Arc::new(CwdRec::default());
        let reg = Arc::new(CwdCapRegistry { rec: rec.clone() });
        let ex = WorkflowExecutor::new(reg);
        let ctx = WorkflowRunContext {
            session_cwd: Some(SessionCwd::parse("/req").unwrap()),
            make_rich_sink: None,
            ..WorkflowRunContext::default()
        };
        let _evs: Vec<_> = ex
            .run_from_with_context(
                review_graph(), // 3 nodes: codex, claude, synth
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
                HashMap::new(),
                ctx,
            )
            .collect::<Vec<_>>()
            .await;
        let cwds = rec.cwds.lock().unwrap();
        assert_eq!(cwds.len(), 3, "all 3 nodes must call configure_session");
        for cwd in cwds.iter() {
            assert_eq!(
                cwd.as_ref().map(|c| c.as_str()),
                Some("/req"),
                "every node must receive cwd=/req, got {:?}",
                cwd
            );
        }
    }

    /// `run_from_with_context` with `WorkflowRunContext::default()` (None cwd) →
    /// every node's `configure_session` receives `spec.cwd == None`.
    #[tokio::test]
    async fn run_from_with_context_cwd_none_every_node() {
        let rec = Arc::new(CwdRec::default());
        let reg = Arc::new(CwdCapRegistry { rec: rec.clone() });
        let ex = WorkflowExecutor::new(reg);
        let _evs: Vec<_> = ex
            .run_from_with_context(
                review_graph(),
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
                HashMap::new(),
                WorkflowRunContext::default(),
            )
            .collect::<Vec<_>>()
            .await;
        let cwds = rec.cwds.lock().unwrap();
        assert_eq!(cwds.len(), 3, "all 3 nodes must call configure_session");
        for cwd in cwds.iter() {
            assert!(
                cwd.is_none(),
                "every node must receive cwd=None, got {:?}",
                cwd
            );
        }
    }

    /// `run_with_context` (scratch, no seed) propagates cwd to every node.
    #[tokio::test]
    async fn run_with_context_cwd_set_reaches_every_node() {
        let rec = Arc::new(CwdRec::default());
        let reg = Arc::new(CwdCapRegistry { rec: rec.clone() });
        let ex = WorkflowExecutor::new(reg);
        let ctx = WorkflowRunContext {
            session_cwd: Some(SessionCwd::parse("/req2").unwrap()),
            make_rich_sink: None,
            ..WorkflowRunContext::default()
        };
        let _evs: Vec<_> = ex
            .run_with_context(
                review_graph(),
                "DIFF".into(),
                "r".into(),
                CancellationToken::new(),
                ctx,
            )
            .collect::<Vec<_>>()
            .await;
        let cwds = rec.cwds.lock().unwrap();
        assert_eq!(cwds.len(), 3, "all 3 nodes must call configure_session");
        for cwd in cwds.iter() {
            assert_eq!(
                cwd.as_ref().map(|c| c.as_str()),
                Some("/req2"),
                "every node must receive cwd=/req2, got {:?}",
                cwd
            );
        }
    }

    /// Seed contains a non-root node (b, which depends on a) but NOT its upstream (a).
    /// This violates the closure invariant → stream yields ConfigInvalid.
    ///
    /// Graph: a → b → c  (pipeline_threads_output_to_input shape)
    #[tokio::test]
    async fn run_from_seed_not_closed_errors() {
        let mk = |reply: &str| (reply.to_string(), Arc::new(Rec::default()));
        let reg = Arc::new(FakeRegistry {
            backends: [
                ("a".to_string(), mk("AOUT")),
                ("b".to_string(), mk("BOUT")),
                ("c".to_string(), mk("COUT")),
            ]
            .into(),
        });

        // Graph: a → b → c
        let g = Arc::new(WorkflowGraph {
            id: WorkflowId::parse("p").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("a").unwrap(),
                    agent: AgentId::parse("a").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("b").unwrap(),
                    agent: AgentId::parse("b").unwrap(),
                    prompt_template: "got {{a}}".into(),
                    inputs: vec![NodeId::parse("a").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("c").unwrap(),
                    agent: AgentId::parse("c").unwrap(),
                    prompt_template: "got {{b}}".into(),
                    inputs: vec![NodeId::parse("b").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        });

        // Seed only `b` without its upstream `a` → closure violation.
        let seed: HashMap<String, (String, bool, Option<UsageSnapshot>)> =
            [("b".to_string(), ("BOUT".to_string(), true, None))].into();

        let ex = WorkflowExecutor::new(reg);
        let evs: Vec<_> = ex
            .run_from(g, "inp".into(), "r".into(), CancellationToken::new(), seed)
            .collect::<Vec<_>>()
            .await;

        assert_eq!(evs.len(), 1, "should yield exactly one error event");
        let err = evs[0].as_ref().unwrap_err();
        assert!(
            matches!(err, BridgeError::ConfigInvalid { reason } if reason.contains("closed under inputs")),
            "expected ConfigInvalid about closure, got: {err:?}"
        );
    }
    // ---- slice 2c2: the workflow-level checkout disposition (P3, P6) ----

    /// Records every workflow-level settlement, and fails whichever node it is told to.
    #[derive(Default)]
    struct SchedulerSignals {
        other_gate: tokio::sync::Notify,
        other_entered: tokio::sync::Notify,
        fail_gate: tokio::sync::Notify,
        barrier_entered: tokio::sync::Notify,
        barrier_gate: tokio::sync::Notify,
        cancel_gate: tokio::sync::Notify,
        hold_cancel: bool,
        gate_failure: Option<bool>,
        cancel_seen: tokio::sync::Notify,
    }

    struct TerminalizationHarness {
        clock: Arc<dyn bridge_core::attempt_activity::MonotonicClock>,
        flight: Mutex<Option<(Arc<RetainedResourceFlight>, bool, bool)>>,
        cancel_release: tokio::sync::Notify,
        cancel_started: tokio::sync::Notify,
        cancel_calls: AtomicUsize,
        cancel_completed: AtomicUsize,
    }

    impl TerminalizationHarness {
        fn attach(&self, session: &SessionId) {
            let attempt = AttemptId::parse("attempt-35111111111111111111111111111111").unwrap();
            let reservation = ResourceFlightRegistryV1::new(attempt.clone())
                .reserve(RetainedResourceFlightConfigV1 {
                    flight_id: ResourceFlightIdV1::mint().unwrap(),
                    attempt_id: attempt,
                    key: ResourceFlightKeyV1::AcpGeneration {
                        generation: session.as_str().to_owned(),
                    },
                    journal: Arc::new(InMemoryResourceFlightJournal::new(16)),
                    clock: self.clock.clone(),
                    result_publisher: Arc::new(NoopResourceFlightResultPublisher),
                })
                .unwrap();
            let flight = reservation.flight().unwrap().clone();
            let owner = ResourceFlightOwnerV1::new(
                NodeId::parse("claude").unwrap(),
                session.as_str().to_owned(),
            )
            .unwrap();
            flight.attach_owner(owner).unwrap();
            *self.flight.lock().unwrap() = Some((flight, false, false));
        }

        fn begin_cancel(&self, session: &SessionId) {
            let flight = self.flight.lock().unwrap().as_ref().unwrap().0.clone();
            let owner = ResourceFlightOwnerV1::new(
                NodeId::parse("claude").unwrap(),
                session.as_str().to_owned(),
            )
            .unwrap();
            flight.close_admission().unwrap();
            flight
                .journal_intent(ResourceActionIntentV1 {
                    initiator: owner,
                    capability_digest: Sha256HexV1::parse("1".repeat(64)).unwrap(),
                    cause: None,
                })
                .unwrap();
            flight.begin_journaled_dispatch().unwrap();
        }

        fn transfer(&self, reason: BoundedRecoveryReasonV1) -> CleanupDeadlineTransferV1 {
            let flight = self.flight.lock().unwrap().as_ref().unwrap().0.clone();
            let transfer = flight.transfer_cleanup_deadline_now(reason).unwrap();
            if matches!(transfer, CleanupDeadlineTransferV1::Transferred { .. }) {
                self.flight.lock().unwrap().as_mut().unwrap().1 = true;
            }
            transfer
        }
    }

    impl RichEventSinkFactory for TerminalizationHarness {
        fn make(&self, _node: &NodeId) -> Arc<dyn bridge_core::ports::RichEventSink> {
            Arc::new(RecordingRichSink::default())
        }

        fn monotonic_clock(
            &self,
        ) -> Option<Arc<dyn bridge_core::attempt_activity::MonotonicClock>> {
            Some(self.clock.clone())
        }
    }

    #[derive(Default)]
    struct SettlementBackend {
        settlements: Mutex<Vec<(String, WorkflowCheckoutOutcomeV1)>>,
        fail_prompt_for: Option<&'static str>,
        budget_refusal: bool,
        fail_transfer: bool,
        cleanups: AtomicUsize,
        root_cleanup_advance_ms: u64,
        scheduler: Option<Arc<SchedulerSignals>>,
        terminalization: Option<Arc<TerminalizationHarness>>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for SettlementBackend {
        async fn prompt(
            &self,
            session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            if self
                .fail_prompt_for
                .is_some_and(|node| session.as_str().contains(node))
            {
                if let Some(signals) = self
                    .scheduler
                    .as_ref()
                    .filter(|state| state.gate_failure == Some(true))
                {
                    signals.fail_gate.notified().await;
                }
                return Err(if self.budget_refusal {
                    BridgeError::BudgetRefused {
                        refusal: Box::new(bridge_core::governance::BudgetRefusalV1::new(
                            bridge_core::governance::BudgetRefusalReasonV1::LimitExceeded,
                        )),
                    }
                } else {
                    BridgeError::StoreFailure
                });
            }
            if let Some(signals) = self
                .scheduler
                .as_ref()
                .filter(|state| state.gate_failure.is_some() && session.as_str().contains("claude"))
            {
                signals.other_entered.notify_one();
                let signals = signals.clone();
                return Ok(Box::pin(futures::stream::once(async move {
                    signals.other_gate.notified().await;
                    Ok(Update::Done {
                        stop_reason: "end_turn".into(),
                        prefix_attestation: Default::default(),
                    })
                })));
            }
            Ok(Box::pin(tokio_stream::iter(vec![
                Ok(Update::FinalAnswer("OK".into())),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ])))
        }

        async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
            if let Some(harness) = self
                .terminalization
                .as_ref()
                .filter(|_| session.as_str().contains("claude"))
            {
                harness.begin_cancel(session);
                harness.cancel_calls.fetch_add(1, Ordering::SeqCst);
                harness.cancel_started.notify_one();
                harness.cancel_release.notified().await;
                harness.cancel_completed.fetch_add(1, Ordering::SeqCst);
            }
            if let Some(signals) = &self.scheduler {
                signals.cancel_seen.notify_one();
                if signals.hold_cancel {
                    signals.cancel_gate.notified().await;
                }
            }
            Ok(())
        }
        async fn configure_bound_session(
            &self,
            session: &SessionId,
            _spec: &bridge_core::execution_policy::BoundSessionSpecV1,
        ) -> Result<(), BridgeError> {
            if let Some(harness) = self
                .terminalization
                .as_ref()
                .filter(|_| session.as_str().contains("claude"))
            {
                harness.attach(session);
            }
            Ok(())
        }

        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            Ok(self
                .terminalization
                .as_ref()
                .map_or(BackendResourceFlightV1::LegacyV2, |_| {
                    BackendResourceFlightV1::ProtectedV3
                }))
        }

        fn transfer_cleanup_deadline_v1(
            &self,
            _session: &SessionId,
            reason: BoundedRecoveryReasonV1,
        ) -> Result<CleanupDeadlineTransferV1, BridgeError> {
            if self.fail_transfer {
                return Err(BridgeError::StoreFailure);
            }
            self.terminalization
                .as_ref()
                .map(|harness| harness.transfer(reason))
                .ok_or(BridgeError::ResourceFlightUnsupported)
        }

        async fn forget_session_checked(
            &self,
            session: &SessionId,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            if session.as_str().contains("codex") && self.root_cleanup_advance_ms > 0 {
                tokio::time::advance(std::time::Duration::from_millis(
                    self.root_cleanup_advance_ms,
                ))
                .await;
            }
            self.cleanups.fetch_add(1, Ordering::SeqCst);
            Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete)
        }

        async fn settle_workflow_checkout_v1(
            &self,
            session: &SessionId,
            outcome: WorkflowCheckoutOutcomeV1,
        ) -> CheckoutSettlementV1 {
            if let Some(harness) = self
                .terminalization
                .as_ref()
                .filter(|_| session.as_str().contains("claude"))
            {
                let mut flight = harness.flight.lock().unwrap();
                let state = flight.as_mut().unwrap();
                state.2 = Arc::strong_count(&state.0) > 1;
            }
            self.settlements
                .lock()
                .unwrap()
                .push((session.as_str().to_owned(), outcome));
            CheckoutSettlementV1::NoCheckoutUnderCustody
        }
    }

    struct SettlementRegistry {
        backend: Arc<SettlementBackend>,
    }

    #[async_trait::async_trait]
    impl AgentRegistry for SettlementRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            Ok(Resolved {
                entry: Arc::new(minimal_entry(id)),
                backend: self.backend.clone(),
                lease: Box::new(NoopLease),
            })
        }
        fn bind_entry_use(&self, id: &AgentId) -> Option<BoundEntryUseV1> {
            let entry = Arc::new(minimal_entry(id));
            Some(BoundEntryUseV1 {
                entry: entry.clone(),
                lease: Box::new(NoopLease),
                use_token: bridge_core::ports::EntryUseTokenV1::new(Arc::new(()), &entry, 1),
            })
        }

        async fn resolve_bound(
            &self,
            _bound: &BoundEntryUseV1,
            _effect: &bridge_core::execution_policy::BoundProviderEffectV1,
            _observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<Arc<dyn AgentBackend>, BridgeError> {
            Ok(self.backend.clone())
        }

        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }

        async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        async fn invalidate(&self, _agent: &AgentId) {}

        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    fn settlement_graph(second: &str) -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse("w").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("first").unwrap(),
                    agent: AgentId::parse("codex").unwrap(),
                    prompt_template: "echo {{input}}".into(),
                    inputs: vec![],
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse(second).unwrap(),
                    agent: AgentId::parse("codex").unwrap(),
                    prompt_template: "echo {{first}}".into(),
                    inputs: vec![NodeId::parse("first").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        })
    }
    fn frozen_test_run_spec(
        graph: WorkflowGraph,
        controls: bridge_core::execution_policy::FrozenWorkflowControlsV1,
        ledger: LedgerAdmissionV1,
    ) -> Arc<WorkflowRunSpecV1> {
        let entry = minimal_entry(&AgentId::parse("codex").unwrap());
        let attempt_id = AttemptId::parse("attempt-35111111111111111111111111111111").unwrap();
        let source = SessionCwd::parse("/repo/source").unwrap();
        let mut nodes = graph.nodes.iter().collect::<Vec<_>>();
        nodes.sort_by(|left, right| left.id.cmp(&right.id));
        let identities = nodes
            .into_iter()
            .enumerate()
            .map(|(ordinal, node)| {
                let node = PolicyNodeRefV1::from_node_id(
                    u32::try_from(ordinal).unwrap(),
                    node.id.as_str(),
                );
                let provider = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
                    entry: &entry,
                    overrides: None,
                    node: node.clone(),
                    logical_session: FrozenProviderLogicalSessionV1::Execute {
                        candidate_ordinal: 0,
                    },
                    checkout: freeze_direct_checkout_v1(source.clone()),
                    provider_effect_key: None,
                })
                .unwrap();
                freeze_node_execution_identity_v1(node, vec![provider]).unwrap()
            })
            .collect();

        Arc::new(
            WorkflowRunSpecV1::build(
                attempt_id,
                graph,
                controls,
                Some(source),
                identities,
                ledger,
            )
            .unwrap(),
        )
    }
    fn frozen_settlement_run_spec() -> Arc<WorkflowRunSpecV1> {
        let mut graph = (*settlement_graph("second")).clone();
        graph.controls = Some(WorkflowControlDefaultsV1::default());
        let controls = resolve_execution_policy_v1(
            graph.controls.as_ref().unwrap(),
            &ExecutionPolicyInvocationV1::default(),
            false,
            PolicyActivationV1::Production,
        )
        .unwrap();
        frozen_test_run_spec(
            graph,
            controls,
            LedgerAdmissionV1::HistoryLedgerAdmitted {
                kind: HistoryAllocationKindV1::Configured,
            },
        )
    }

    async fn run_for_settlement(
        graph: Arc<WorkflowGraph>,
        backend: Arc<SettlementBackend>,
        cancel: CancellationToken,
    ) -> Vec<(String, WorkflowCheckoutOutcomeV1)> {
        let registry = Arc::new(SettlementRegistry {
            backend: backend.clone(),
        });
        let _events = WorkflowExecutor::new(registry)
            .run(graph, "input".into(), "settle-run".into(), cancel)
            .collect::<Vec<_>>()
            .await;
        let settlements = backend.settlements.lock().unwrap().clone();
        settlements
    }
    async fn assert_frozen_post_recording_fault_settles_once(
        fault: PostRecordingExitFaultForTest,
        expected_settlements: usize,
    ) {
        let backend = Arc::new(SettlementBackend::default());
        let run_spec = frozen_settlement_run_spec();
        let context = WorkflowDiagnosticContext::in_memory(WorkflowRunContext {
            session_cwd: run_spec.requested_session_cwd.clone(),
            post_recording_exit_fault: Some(fault),
            ..WorkflowRunContext::default()
        })
        .with_frozen_run_spec(run_spec.clone(), None)
        .unwrap();
        let events = WorkflowExecutor::new(Arc::new(SettlementRegistry {
            backend: backend.clone(),
        }))
        .run_with_diagnostic_context(
            Arc::new(run_spec.graph.clone()),
            "input".into(),
            "settlement-fault".into(),
            CancellationToken::new(),
            context,
        )
        .collect::<Vec<_>>()
        .await;

        assert!(matches!(
            events.last(),
            Some(Err(BridgeError::InvalidStateTransition))
        ));
        let settlements = backend.settlements.lock().unwrap().clone();
        assert_eq!(settlements.len(), expected_settlements, "{settlements:?}");
        let unique_sessions = settlements
            .iter()
            .map(|(session, _)| session)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(unique_sessions.len(), settlements.len(), "{settlements:?}");
        assert!(
            settlements.iter().all(|(_, outcome)| *outcome
                == WorkflowCheckoutOutcomeV1::NotHealthy(
                    CheckoutPreservationReasonV1::NodeFailure
                )),
            "{settlements:?}"
        );
    }
    #[tokio::test]
    async fn a_policy_finalize_error_settles_before_yielding() {
        assert_frozen_post_recording_fault_settles_once(
            PostRecordingExitFaultForTest::PolicyFinalize,
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn an_encode_error_settles_before_yielding() {
        assert_frozen_post_recording_fault_settles_once(PostRecordingExitFaultForTest::Encode, 1)
            .await;
    }

    #[tokio::test]
    async fn an_invariant_error_settles_every_recorded_checkout_before_yielding() {
        assert_frozen_post_recording_fault_settles_once(
            PostRecordingExitFaultForTest::Invariant,
            2,
        )
        .await;
    }
    #[tokio::test]
    async fn a_pre_recording_validation_error_settles_no_checkout() {
        let backend = Arc::new(SettlementBackend::default());
        let registry = Arc::new(SettlementRegistry {
            backend: backend.clone(),
        });
        let seed = [("unknown".to_string(), ("seed".to_string(), true, None))]
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        let events = WorkflowExecutor::new(registry)
            .run_from(
                settlement_graph("second"),
                "input".into(),
                "pre-recording".into(),
                CancellationToken::new(),
                seed,
            )
            .collect::<Vec<_>>()
            .await;
        assert!(matches!(
            events.as_slice(),
            [Err(BridgeError::ConfigInvalid { .. })]
        ));
        assert!(backend.settlements.lock().unwrap().is_empty());
    }

    /// §5.1's healthy path, from the executor's side: after EVERY node is terminal and every one
    /// of them completed, the post-loop pass settles each materialized checkout with the one
    /// outcome that can mint deletion authority.
    /// The harvest-audit error is post-recording. Its settlement must complete before the error is
    /// yielded because this consumer intentionally drops the stream as soon as it observes it.
    #[tokio::test]
    async fn a_harvest_error_settles_before_a_consumer_can_drop_the_stream() {
        let backend = Arc::new(SettlementBackend::default());
        let registry = Arc::new(SettlementRegistry {
            backend: backend.clone(),
        });
        let mut graph = settlement_graph("second");
        Arc::get_mut(&mut graph)
            .expect("the fixture graph has one owner")
            .nodes[0]
            .harvest_sanitization = Some(HarvestSanitizationMode::AttestedPrefixV1);
        let ctx = WorkflowRunContext {
            task_id: Some(bridge_core::ids::TaskId::parse("task-settlement-error").unwrap()),
            harvest_audit_store: Arc::new(FailingHarvestAuditStore),
            ..WorkflowRunContext::default()
        };
        let mut stream = WorkflowExecutor::new(registry).run_with_context(
            graph,
            "input".into(),
            "settlement-error".into(),
            CancellationToken::new(),
            ctx,
        );
        let saw_error = loop {
            let event = stream.next().await.expect("the audit error is terminal");
            if matches!(event, Err(BridgeError::HarvestAuditPersistFailed { .. })) {
                break true;
            }
        };
        assert!(saw_error);
        drop(stream);
        let settlements = backend.settlements.lock().unwrap().clone();
        assert_eq!(
            settlements.len(),
            1,
            "the recorded checkout settled exactly once"
        );
        assert_eq!(
            settlements[0].1,
            WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::NodeFailure)
        );
    }
    ///
    /// Discriminates a pass that never runs (no settlements at all) and one that settles per node
    /// rather than per checkout.
    #[tokio::test]
    async fn a_globally_healthy_workflow_settles_every_checkout_as_healthy() {
        let backend = Arc::new(SettlementBackend::default());

        let settlements = run_for_settlement(
            settlement_graph("second"),
            backend,
            CancellationToken::new(),
        )
        .await;

        assert_eq!(settlements.len(), 2, "one per configured session");
        assert!(
            settlements
                .iter()
                .all(|(_, outcome)| *outcome == WorkflowCheckoutOutcomeV1::GloballyHealthy),
            "{settlements:?}"
        );
        assert!(settlements.iter().any(|(s, _)| s.contains("first")));
        assert!(settlements.iter().any(|(s, _)| s.contains("second")));
    }

    /// §5.1's "a successful sibling cannot delete useful work before a later sibling determines
    /// the workflow outcome", at the executor: the FIRST node completed cleanly and its checkout is
    /// still settled as NOT healthy, because a later node failed.
    ///
    /// This is the outcome-driven "cancel cannot delete" row of the §6 matrix, and it is the exact
    /// case that makes the deferral worth having.
    ///
    /// Discriminates a health test computed from the terminal node's disposition alone.
    #[tokio::test]
    async fn a_completed_node_is_settled_not_healthy_when_a_later_node_fails() {
        let backend = Arc::new(SettlementBackend {
            fail_prompt_for: Some("second"),
            ..SettlementBackend::default()
        });

        let settlements = run_for_settlement(
            settlement_graph("second"),
            backend,
            CancellationToken::new(),
        )
        .await;

        assert_eq!(settlements.len(), 2);
        assert!(
            settlements.iter().all(|(_, outcome)| *outcome
                == WorkflowCheckoutOutcomeV1::NotHealthy(
                    CheckoutPreservationReasonV1::NodeFailure
                )),
            "every materialized checkout preserves, including the node that completed earlier: \
             {settlements:?}"
        );
        let (completed, _) = settlements
            .iter()
            .find(|(session, _)| session.contains("first"))
            .expect("the completed node's checkout is settled too");
        assert!(completed.contains("first"));
    }

    /// A cancelled run settles with the CANCELLATION reason, not the failure one — the trigger
    /// ends up in a durable R2f2 claim, so naming it wrongly would misattribute the work.
    ///
    /// Discriminates a settlement that derives the reason from `WorkflowOutcome` alone: a
    /// cancellation that lands after the terminal node completed still reports `Completed` there.
    #[tokio::test]
    async fn a_cancelled_workflow_settles_every_checkout_as_cancelled() {
        let backend = Arc::new(SettlementBackend::default());
        let cancel = CancellationToken::new();
        let registry = Arc::new(SettlementRegistry {
            backend: backend.clone(),
        });
        let mut stream = WorkflowExecutor::new(registry).run(
            settlement_graph("second"),
            "input".into(),
            "settle-cancel".into(),
            cancel.clone(),
        );
        // Let the first node start and finish, then cancel before the run terminalizes.
        let mut seen = 0;
        while let Some(event) = stream.next().await {
            if matches!(event, Ok(WorkflowEvent::NodeFinished { .. })) {
                seen += 1;
                if seen == 1 {
                    cancel.cancel();
                }
            }
        }

        let settlements = backend.settlements.lock().unwrap().clone();
        assert!(!settlements.is_empty());
        assert!(
            settlements.iter().all(|(_, outcome)| *outcome
                == WorkflowCheckoutOutcomeV1::NotHealthy(
                    CheckoutPreservationReasonV1::Cancellation
                )),
            "{settlements:?}"
        );
    }

    /// The §5.1 health test, clause by clause, with a discriminating case for each.
    ///
    /// Written against the extracted predicate BECAUSE two of the clauses are unreachable through
    /// the executor's graph vocabulary (see the doc comment on `workflow_checkout_outcome`): a
    /// `WorkflowGraph` has one terminal node, so "terminal completed, sibling failed" is not a
    /// legal graph in this slice. Testing them here is the honest alternative to a defensive
    /// conjunct with no evidence at all.
    ///
    /// Discriminates each clause independently — drop any one and exactly one row goes red.
    #[test]
    fn the_global_health_test_requires_every_clause() {
        let healthy = |outcome, cleanup, cancelled, nodes: Vec<NodeDisposition>| {
            workflow_checkout_outcome(&outcome, cleanup, cancelled, nodes.into_iter())
        };
        let all_done = vec![NodeDisposition::Completed, NodeDisposition::Completed];

        assert_eq!(
            healthy(
                WorkflowOutcome::Completed,
                WorkflowCleanupDisposition::Complete,
                false,
                all_done.clone()
            ),
            WorkflowCheckoutOutcomeV1::GloballyHealthy,
            "the only healthy row"
        );
        assert_eq!(
            healthy(
                WorkflowOutcome::Completed,
                WorkflowCleanupDisposition::NotNeeded,
                false,
                vec![]
            ),
            WorkflowCheckoutOutcomeV1::GloballyHealthy,
            "no cleanup observed at all is not a cleanup failure"
        );
        // Clause: the terminal outcome itself.
        assert_eq!(
            healthy(
                WorkflowOutcome::CompletedDegraded,
                WorkflowCleanupDisposition::Complete,
                false,
                all_done.clone()
            ),
            WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::NodeFailure),
            "degraded is a preserving outcome in its own right"
        );
        // Clause: every node disposition. THE sibling case.
        for sibling in [
            NodeDisposition::Failed,
            NodeDisposition::CompletedDegraded,
            NodeDisposition::SkippedDependency,
            NodeDisposition::NotStartedPolicy,
            NodeDisposition::Canceled,
        ] {
            let outcome = healthy(
                WorkflowOutcome::Completed,
                WorkflowCleanupDisposition::Complete,
                false,
                vec![NodeDisposition::Completed, sibling],
            );
            assert!(
                !outcome.authorizes_deletion(),
                "a completed terminal must not authorize deleting a {sibling:?} sibling's checkout"
            );
        }
        // Clause: cleanup ambiguity.
        assert!(!healthy(
            WorkflowOutcome::Completed,
            WorkflowCleanupDisposition::Failed,
            false,
            all_done.clone()
        )
        .authorizes_deletion());
        // Clause: cancellation, independent of the terminal disposition, and it names its own
        // reason rather than borrowing the failure one.
        assert_eq!(
            healthy(
                WorkflowOutcome::Completed,
                WorkflowCleanupDisposition::Complete,
                true,
                all_done
            ),
            WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::Cancellation)
        );
        assert_eq!(
            healthy(
                WorkflowOutcome::Canceled,
                WorkflowCleanupDisposition::Complete,
                false,
                vec![NodeDisposition::Canceled]
            ),
            WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::Cancellation)
        );
    }

    /// The tracker extension itself (R-9): it keys checkouts by node, dedupes an owner that is
    /// recorded twice (the same session re-configured on a retry), and keeps two owners apart when
    /// the backend instance differs — which is what a registry invalidation between attempts
    /// produces, and what makes "settle only the last one" lose a checkout.
    #[test]
    fn the_tracker_records_one_owner_per_distinct_session_and_backend() {
        let tracker = WorkflowCleanupTracker::default();
        let node = NodeId::parse("only").unwrap();
        let session = SessionId::parse("s-1").unwrap();
        let other_session = SessionId::parse("s-2").unwrap();
        let first: Arc<dyn AgentBackend> = Arc::new(SettlementBackend::default());
        let second: Arc<dyn AgentBackend> = Arc::new(SettlementBackend::default());

        tracker.record_checkout(&node, &session, &first);
        tracker.record_checkout(&node, &session, &first);
        tracker.record_checkout(&node, &session, &second);
        tracker.record_checkout(&node, &other_session, &first);

        let owners = tracker.materialized_checkouts();
        assert_eq!(owners.len(), 3, "the exact re-record is the only dedupe");
        assert!(owners.iter().all(|(recorded, _)| *recorded == node));
        assert_eq!(
            tracker.node_observation(&node).0.disposition,
            NodeCleanupDispositionV1::NotNeeded,
            "recording a checkout must not look like a cleanup observation"
        );
    }
    mod slice4h2_mux {
        use super::*;
        use bridge_core::attempt_activity::SystemMonotonicClock;
        use bridge_core::execution_policy::{
            resolve_execution_policy_with_readiness_v1, DeadlineActivationV2::ManualOnlyR2f1a,
            FanOutPolicyV1, SchedulerActivationReadinessV1 as Readiness,
        };
        use NodeCleanupDispositionV1::{Complete as Clean, UnknownLegacy as Xfer};
        use NodePrimaryDispositionV1::{
            CanceledPolicy, CanceledWorkflow, Failed, NotStartedPolicy,
        };
        use WorkflowOutcome::{Canceled as WfCanceled, Failed as WfFailed};

        struct PausedSchedulerClock(tokio::time::Instant);

        impl bridge_core::attempt_activity::MonotonicClock for PausedSchedulerClock {
            fn elapsed_ms(&self) -> u64 {
                self.0.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
            }
        }

        fn fanout_spec(
            mut graph: WorkflowGraph,
            fan_out: FanOutPolicyV1,
            readiness: Readiness,
        ) -> Arc<WorkflowRunSpecV1> {
            let defaults = WorkflowControlDefaultsV1 {
                fan_out: Some(fan_out),
                ..Default::default()
            };
            let controls = resolve_execution_policy_with_readiness_v1(
                &defaults,
                &ExecutionPolicyInvocationV1::default(),
                false,
                readiness,
                PolicyActivationV1::Production,
            )
            .unwrap();
            graph.controls = Some(defaults);
            frozen_test_run_spec(graph, controls, LedgerAdmissionV1::DurablePrimaryTaskStore)
        }

        fn fail_fast_spec(graph: WorkflowGraph, readiness: Readiness) -> Arc<WorkflowRunSpecV1> {
            fanout_spec(graph, FanOutPolicyV1::FailFast, readiness)
        }

        fn review_fail_fast_spec(readiness: Readiness) -> Arc<WorkflowRunSpecV1> {
            let mut graph = (*review_graph()).clone();
            graph
                .nodes
                .iter_mut()
                .for_each(|node| node.agent = AgentId::parse("codex").unwrap());
            fail_fast_spec(graph, readiness)
        }

        fn backend(gate_failure: Option<bool>) -> Arc<SettlementBackend> {
            Arc::new(SettlementBackend {
                fail_prompt_for: Some("codex"),
                scheduler: Some(Arc::new(SchedulerSignals {
                    gate_failure,
                    ..Default::default()
                })),
                ..Default::default()
            })
        }

        async fn collect_scheduler_with_spec(
            spec: Arc<WorkflowRunSpecV1>,
            backend: Arc<SettlementBackend>,
            cancel: CancellationToken,
            barrier: PolicyTriggerBarrier,
            fault: Option<PostRecordingExitFaultForTest>,
        ) -> Vec<Result<WorkflowEvent, BridgeError>> {
            let context = WorkflowDiagnosticContext::in_memory(WorkflowRunContext {
                session_cwd: spec.requested_session_cwd.clone(),
                post_recording_exit_fault: fault,
                ..Default::default()
            })
            .with_policy_trigger_barrier(barrier)
            .with_frozen_run_spec(spec.clone(), None)
            .unwrap();
            WorkflowExecutor::new(Arc::new(SettlementRegistry { backend }))
                .run_with_diagnostic_context(
                    Arc::new(spec.graph.clone()),
                    "input".into(),
                    "scheduler-regression".into(),
                    cancel,
                    context,
                )
                .collect()
                .await
        }

        async fn collect_terminalization(
            spec: Arc<WorkflowRunSpecV1>,
            backend: Arc<SettlementBackend>,
            cancel: CancellationToken,
        ) -> Vec<Result<WorkflowEvent, BridgeError>> {
            let harness = backend.terminalization.as_ref().unwrap();
            let signals = backend.scheduler.as_ref().unwrap().clone();
            let finished = signals.clone();
            let context = WorkflowDiagnosticContext::in_memory(WorkflowRunContext {
                session_cwd: spec.requested_session_cwd.clone(),
                make_rich_sink: Some(harness.clone()),
                post_recording_exit_fault: Some(PostRecordingExitFaultForTest::SchedulerArmed(
                    false,
                )),
                ..Default::default()
            })
            .with_policy_trigger_barrier(Arc::new(move |_| {
                let signals = signals.clone();
                Box::pin(async move {
                    signals.barrier_entered.notify_one();
                    signals.barrier_gate.notified().await;
                    PolicyTriggerBarrierResultV1::PrimaryFailed
                })
            }))
            .with_frozen_run_spec(spec.clone(), None)
            .unwrap();
            WorkflowExecutor::new(Arc::new(SettlementRegistry { backend }))
                .run_with_diagnostic_context(
                    Arc::new(spec.graph.clone()),
                    "input".into(),
                    "slice4i-terminalization".into(),
                    cancel,
                    context,
                )
                .inspect(move |event| {
                    if matches!(event, Ok(WorkflowEvent::NodeFinished { node, .. }) if node.as_str() == "codex") {
                        finished.fail_gate.notify_one();
                    }
                })
                .collect()
                .await
        }

        async fn collect_scheduler(
            backend: Arc<SettlementBackend>,
            cancel: CancellationToken,
            barrier: PolicyTriggerBarrier,
            fault: Option<PostRecordingExitFaultForTest>,
        ) -> Vec<Result<WorkflowEvent, BridgeError>> {
            collect_scheduler_with_spec(
                review_fail_fast_spec(Readiness::Armed),
                backend,
                cancel,
                barrier,
                fault,
            )
            .await
        }

        async fn soon<T>(future: impl Future<Output = T>) -> T {
            tokio::time::timeout(std::time::Duration::from_secs(2), future)
                .await
                .unwrap()
        }

        type MuxFut = Pin<Box<dyn Future<Output = ()> + Send>>;

        #[tokio::test]
        async fn pending_barrier_keeps_cancellation_arm_live() {
            let backend = backend(Some(false));
            let signals = backend.scheduler.as_ref().unwrap().clone();
            let barrier: PolicyTriggerBarrier = Arc::new({
                let signals = signals.clone();
                move |_| {
                    let signals = signals.clone();
                    Box::pin(async move {
                        signals.fail_gate.notify_one();
                        signals.other_gate.notified().await;
                        PolicyTriggerBarrierResultV1::PrimaryFailed
                    })
                }
            });
            let cancel = CancellationToken::new();
            let task = tokio::spawn(collect_scheduler(
                backend,
                cancel.clone(),
                barrier,
                Some(PostRecordingExitFaultForTest::SchedulerArmed(false)),
            ));
            soon(signals.fail_gate.notified()).await;
            cancel.cancel();
            let observed = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                signals.cancel_seen.notified(),
            )
            .await
            .is_ok();
            assert!(
                observed && !task.is_finished(),
                "cancellation was blocked or the unresolved barrier was dropped"
            );
            signals.other_gate.notify_waiters();
            soon(task).await.unwrap();
        }

        #[tokio::test]
        async fn exhausted_nodes_still_consume_global_cancel_acknowledgement() {
            let cancel = CancellationToken::new();
            let barrier: PolicyTriggerBarrier =
                Arc::new(|_| Box::pin(async { PolicyTriggerBarrierResultV1::PrimaryFailed }));
            let events = soon(collect_scheduler(
                backend(None),
                cancel.clone(),
                barrier,
                Some(PostRecordingExitFaultForTest::SchedulerArmed(false)),
            ))
            .await;
            let evidence = events
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        Ok(WorkflowEvent::NodeFinished {
                            policy_trigger_barrier_result: Some(
                                PolicyTriggerBarrierResultV1::PrimaryFailed
                            ),
                            ..
                        })
                    )
                })
                .count();
            assert!(
                cancel.is_cancelled() && evidence == 1,
                "GlobalCancelAndDrain or its single-shot evidence was lost: {evidence}"
            );
        }

        #[tokio::test]
        async fn acknowledgement_winner_retains_simultaneous_completion_once() {
            let backend = backend(Some(true));
            let signals = backend.scheduler.as_ref().unwrap().clone();
            let barrier: PolicyTriggerBarrier = Arc::new({
                let signals = signals.clone();
                move |_| {
                    signals.other_gate.notify_one();
                    Box::pin(futures::future::pending())
                }
            });
            let task = tokio::spawn(collect_scheduler(
                backend,
                CancellationToken::new(),
                barrier,
                Some(PostRecordingExitFaultForTest::SchedulerArmed(true)),
            ));
            soon(signals.other_entered.notified()).await;
            signals.fail_gate.notify_one();
            let events = soon(task).await.unwrap();
            let terminals = events
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        Ok(WorkflowEvent::NodeFinished {
                            node, ok: false, terminal_json: Some(_), ..
                        }) if node.as_str() == "claude"
                    )
                })
                .count();
            assert_eq!(terminals, 1, "completion terminal/event count");
        }

        async fn mux(index: usize, polls: Arc<AtomicUsize>) -> sa::SchedulerArmV1 {
            let mut inflight = FuturesUnordered::<MuxFut>::new();
            inflight.push(Box::pin(futures::future::poll_fn(move |_| {
                polls.fetch_add(1, Ordering::SeqCst);
                if index == 0 {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            })));
            let ready = |last| index <= last;
            let cancel = CancellationToken::new();
            if ready(2) {
                cancel.cancel();
            }
            let mut barrier = ready(1).then(|| {
                Box::pin(async { PolicyTriggerBarrierResultV1::PrimaryFailed }) as BarrierFut
            });
            let barrier_armed = barrier.is_some();
            let schedule = AttemptScheduleV1::new(Arc::new(SystemMonotonicClock::start()));
            scheduler_select_v1!(
                &mut inflight,
                true,
                &mut barrier,
                barrier_armed,
                false,
                cancel,
                false,
                &schedule,
                0,
                ready(3).then_some(0),
                ready(4).then_some(0),
                ready(5),
                if ready(6) { 0 } else { u64::MAX },
                if index == 8 { 60_000 } else { 0 }
            )
            .arm()
        }

        enum CancellationOrder {
            PolicyThenWorkflow,
            WorkflowThenPolicy,
            PolicyOnly,
        }

        async fn cancellation_order(
            order: CancellationOrder,
        ) -> Vec<Result<WorkflowEvent, BridgeError>> {
            let signals = Arc::new(SchedulerSignals {
                gate_failure: Some(false),
                hold_cancel: true,
                ..Default::default()
            });
            let backend = Arc::new(SettlementBackend {
                fail_prompt_for: Some("codex"),
                scheduler: Some(signals.clone()),
                ..Default::default()
            });
            let barrier: PolicyTriggerBarrier = match order {
                CancellationOrder::WorkflowThenPolicy => Arc::new({
                    let signals = signals.clone();
                    move |_| {
                        let signals = signals.clone();
                        Box::pin(async move {
                            signals.barrier_entered.notify_one();
                            signals.barrier_gate.notified().await;
                            PolicyTriggerBarrierResultV1::PrimaryFailed
                        })
                    }
                }),
                CancellationOrder::PolicyThenWorkflow => Arc::new(|_| {
                    Box::pin(async { PolicyTriggerBarrierResultV1::ServedPrimaryCommitted })
                }),
                CancellationOrder::PolicyOnly => {
                    Arc::new(|_| Box::pin(async { PolicyTriggerBarrierResultV1::PrimaryFailed }))
                }
            };
            let fault = (!matches!(&order, CancellationOrder::WorkflowThenPolicy))
                .then_some(PostRecordingExitFaultForTest::SchedulerArmed(false));
            let cancel = CancellationToken::new();
            let task = tokio::spawn(collect_scheduler(backend, cancel.clone(), barrier, fault));
            match order {
                CancellationOrder::PolicyThenWorkflow => {
                    soon(signals.cancel_seen.notified()).await;
                    cancel.cancel();
                    tokio::task::yield_now().await;
                    tokio::task::yield_now().await;
                }
                CancellationOrder::WorkflowThenPolicy => {
                    soon(signals.barrier_entered.notified()).await;
                    cancel.cancel();
                    signals.barrier_gate.notify_one();
                    soon(signals.cancel_seen.notified()).await;
                }
                CancellationOrder::PolicyOnly => {
                    soon(signals.cancel_seen.notified()).await;
                }
            }
            assert!(!task.is_finished());
            signals.cancel_gate.notify_waiters();
            soon(task).await.unwrap()
        }

        type Events = [Result<WorkflowEvent, BridgeError>];

        fn terminal_json<'a>(events: &'a Events, node: &str) -> &'a str {
            let mut terminals = events.iter().filter_map(|event| match event {
                Ok(WorkflowEvent::NodeFinished {
                    node: finished,
                    terminal_json: Some(terminal),
                    ..
                }) if finished.as_str() == node => Some(terminal.as_str()),
                _ => None,
            });
            let terminal = terminals.next().unwrap();
            assert!(terminals.next().is_none(), "duplicate terminal for {node}");
            terminal
        }

        fn terminal(events: &Events, node: &str) -> NodeTerminalV1 {
            NodeTerminalV1::decode_canonical(terminal_json(events, node).as_bytes()).unwrap()
        }

        fn primary(events: &Events, node: &str) -> NodePrimaryDispositionV1 {
            terminal(events, node).primary
        }

        fn assert_exact_primaries(events: &Events, expected: &[(&str, NodePrimaryDispositionV1)]) {
            let terminal_count = events
                .iter()
                .filter_map(|event| event.as_ref().ok())
                .filter(|event| {
                    matches!(
                        event,
                        WorkflowEvent::NodeFinished {
                            terminal_json: Some(_),
                            ..
                        }
                    )
                })
                .count();
            assert_eq!(terminal_count, expected.len());
            for (node, expected_primary) in expected {
                assert_eq!(primary(events, node), *expected_primary);
            }
        }

        fn is_workflow_terminal(event: &&Result<WorkflowEvent, BridgeError>) -> bool {
            matches!(event, Ok(WorkflowEvent::Terminal { .. }))
        }

        fn artifact(
            events: &Events,
            claude: NodePrimaryDispositionV1,
            synth: NodePrimaryDispositionV1,
            outcome: WorkflowOutcome,
            cleanup: NodeCleanupDispositionV1,
        ) {
            assert_exact_primaries(
                events,
                &[("claude", claude), ("codex", Failed), ("synth", synth)],
            );
            assert_eq!(events.iter().filter(is_workflow_terminal).count(), 1);
            assert_eq!(workflow_terminal(events), outcome);
            assert_eq!(terminal(events, "claude").cleanup.disposition, cleanup);
            assert_eq!(
                terminal(events, "codex").cause,
                Some(NodeCauseV1::from_bridge_error(&BridgeError::StoreFailure))
            );
        }

        fn terminalization_backend(
            clock: Arc<PausedSchedulerClock>,
            root_cleanup_advance_ms: u64,
        ) -> (Arc<SettlementBackend>, Arc<TerminalizationHarness>) {
            let harness = Arc::new(TerminalizationHarness {
                clock,
                flight: Mutex::new(None),
                cancel_release: tokio::sync::Notify::new(),
                cancel_started: tokio::sync::Notify::new(),
                cancel_calls: AtomicUsize::new(0),
                cancel_completed: AtomicUsize::new(0),
            });
            let backend = Arc::new(SettlementBackend {
                fail_prompt_for: Some("codex"),
                root_cleanup_advance_ms,
                scheduler: Some(Arc::new(SchedulerSignals {
                    gate_failure: Some(false),
                    ..Default::default()
                })),
                terminalization: Some(harness.clone()),
                ..Default::default()
            });
            (backend, harness)
        }

        fn release_barrier(backend: &SettlementBackend) {
            backend
                .scheduler
                .as_ref()
                .unwrap()
                .barrier_gate
                .notify_one();
        }

        macro_rules! spawn_terminalization {
            ($spec:expr, $cancel:expr, $root_cleanup_advance_ms:expr) => {{
                let clock = Arc::new(PausedSchedulerClock(tokio::time::Instant::now()));
                let (backend, harness) = terminalization_backend(clock, $root_cleanup_advance_ms);
                let task = tokio::spawn(collect_terminalization($spec, backend.clone(), $cancel));
                (backend, harness, task)
            }};
        }

        async fn assert_budget_drain_bound(external: bool) {
            let spec = review_fail_fast_spec(Readiness::Armed);
            let cutoff = spec.controls.effective_work_cutoff_ms();
            let clock = Arc::new(PausedSchedulerClock(tokio::time::Instant::now()));
            let (mut backend, harness) = terminalization_backend(clock, 0);
            Arc::get_mut(&mut backend).unwrap().budget_refusal = true;
            let signals = backend.scheduler.as_ref().unwrap().clone();
            let cancel = CancellationToken::new();
            let task = tokio::spawn(collect_terminalization(spec, backend, cancel.clone()));
            soon(signals.other_entered.notified()).await;
            soon(signals.fail_gate.notified()).await; // refusal has reached the scheduler
            assert_eq!(harness.cancel_calls.load(Ordering::SeqCst), 0);
            assert!(!task.is_finished()); // budget alone neither cancels nor drops its sibling
            if external {
                cancel.cancel();
            } else {
                tokio::time::advance(std::time::Duration::from_millis(cutoff - 1)).await;
                tokio::task::yield_now().await;
                assert_eq!(harness.cancel_calls.load(Ordering::SeqCst), 0);
                tokio::time::advance(std::time::Duration::from_millis(1)).await;
            }
            soon(harness.cancel_started.notified()).await;
            assert_eq!(harness.cancel_calls.load(Ordering::SeqCst), 1);
            tokio::time::advance(std::time::Duration::from_millis(59_999)).await;
            tokio::task::yield_now().await;
            assert!(!harness.flight.lock().unwrap().as_ref().unwrap().1);
            assert!(!task.is_finished()); // cleanup is still blocked inside cancel()
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            let events = tokio::time::timeout(std::time::Duration::from_millis(1), task)
                .await
                .expect("budget drain lost its bounded cleanup transfer")
                .unwrap();
            assert!(harness.flight.lock().unwrap().as_ref().unwrap().1);
            assert_eq!(harness.cancel_completed.load(Ordering::SeqCst), 0);
            assert!(matches!(
                events.last(),
                Some(Err(BridgeError::BudgetRefused { .. }))
            ));
            assert_eq!(workflow_terminal(&events), WfFailed);
            assert_eq!(
                primary(&events, "claude"),
                if external {
                    CanceledWorkflow
                } else {
                    CanceledPolicy
                }
            );
            assert_eq!(
                primary(&events, "synth"),
                if external {
                    CanceledWorkflow
                } else {
                    NotStartedPolicy
                }
            );
            assert_eq!(terminal(&events, "claude").cleanup.disposition, Xfer);
            assert!(bridge_core::governance::is_budget_stop_terminal_v1(
                &terminal(&events, "codex")
            ));
        }

        #[tokio::test(start_paused = true)]
        async fn budget_drain_retains_absolute_cutoff() {
            assert_budget_drain_bound(false).await;
        }

        #[tokio::test(start_paused = true)]
        async fn budget_drain_retains_external_cleanup_deadline() {
            assert_budget_drain_bound(true).await;
        }

        #[tokio::test(start_paused = true)]
        async fn retained_budget_precedes_secondary_store_failure() {
            for governed in [true, false] {
                let spec = review_fail_fast_spec(Readiness::Armed);
                let clock = Arc::new(PausedSchedulerClock(tokio::time::Instant::now()));
                let (mut backend, harness) = terminalization_backend(clock, 0);
                let fixture = Arc::get_mut(&mut backend).unwrap();
                fixture.budget_refusal = governed;
                fixture.fail_transfer = true;
                let signals = backend.scheduler.as_ref().unwrap().clone();
                signals.barrier_gate.notify_one();
                let cancel = CancellationToken::new();
                let task = tokio::spawn(collect_terminalization(spec, backend, cancel.clone()));
                soon(signals.other_entered.notified()).await;
                soon(signals.fail_gate.notified()).await;
                cancel.cancel();
                soon(harness.cancel_started.notified()).await;
                tokio::time::advance(std::time::Duration::from_secs(60)).await;
                let events = soon(task).await.unwrap();
                let errors: Vec<_> = events
                    .iter()
                    .filter_map(|event| event.as_ref().err())
                    .collect();
                assert_eq!(errors.len(), if governed { 2 } else { 1 }, "{events:?}");
                if governed {
                    assert!(matches!(errors[0], BridgeError::BudgetRefused { .. }));
                }
                assert_eq!(errors.last(), Some(&&BridgeError::StoreFailure));
                assert!(!events.iter().any(|event| matches!(event,
                    Ok(WorkflowEvent::NodeStarted { node, .. }) if node.as_str() == "synth")));
            }
        }

        #[tokio::test(start_paused = true)]
        async fn error_drain_cleanup_deadline_transfers_confirmed_sibling_and_preserves_refused_transfer(
        ) {
            // Issue #195 follow-up: when `run_node` returns `Err(StoreFailure)` under
            // `scheduler_active` while sibling `claude` is wedged inside `backend.cancel()`,
            // the error drain's cleanup deadline must run `preserve_checkout_v1` +
            // `transfer_cleanup_deadline_v1` and terminalize ONLY when transfer is confirmed,
            // while still settling checkouts without hanging when transfer is refused.
            use bridge_core::accounting::{AccountingV1, UsageAttemptV1};
            use bridge_core::harvest::{
                HarvestAuditBundleV1, HarvestAuditCommit, HarvestAuditStore,
                HarvestAuditStoreError, HarvestRawRecordV1, HarvestSanitizationDecisionV1,
            };
            use bridge_core::ids::AttemptIdentity;
            use bridge_core::task_store::{
                ResumeClaim, TaskProgressSnapshot, TaskRecord, TaskRecordStatus, TaskStore,
            };

            struct FailCodexStore {
                claude_entered: Arc<tokio::sync::Notify>,
            }
            #[async_trait::async_trait]
            impl HarvestAuditStore for FailCodexStore {
                async fn commit_bundle(
                    &self,
                    _: HarvestRawRecordV1,
                    _: HarvestSanitizationDecisionV1,
                ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
                    unreachable!()
                }
                async fn get_by_audit_id(
                    &self,
                    _: &str,
                ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                    unreachable!()
                }
                async fn get_by_attempt_key(
                    &self,
                    _: &str,
                    _: &str,
                    _: u32,
                    _: &str,
                ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                    unreachable!()
                }
                async fn list_by_task_id(
                    &self,
                    _: &str,
                    _: Option<&str>,
                    _: u32,
                ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                    unreachable!()
                }
            }
            #[async_trait::async_trait]
            impl TaskStore for FailCodexStore {
                async fn start_usage_attempt_v1(
                    &self,
                    row: &UsageAttemptV1,
                ) -> Result<(), BridgeError> {
                    if row.attribution.node.as_deref() == Some("codex") {
                        self.claude_entered.notified().await;
                        return Err(BridgeError::StoreFailure);
                    }
                    Ok(())
                }
                async fn update_usage_attempt_v1(
                    &self,
                    _: &str,
                    _: bool,
                    _: Option<UsageSnapshot>,
                    _: bool,
                ) -> Result<(), BridgeError> {
                    Ok(())
                }
                async fn create(&self, _: &TaskRecord) -> Result<(), BridgeError> {
                    unreachable!()
                }
                async fn set_terminal(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: TaskRecordStatus,
                    _: Option<&str>,
                    _: Option<&str>,
                    _: i64,
                ) -> Result<(), BridgeError> {
                    unreachable!()
                }
                async fn get(
                    &self,
                    _: &bridge_core::ids::TaskId,
                ) -> Result<Option<TaskRecord>, BridgeError> {
                    unreachable!()
                }
                async fn list(&self, _: usize) -> Result<Vec<TaskRecord>, BridgeError> {
                    unreachable!()
                }
                async fn sweep_interrupted(&self, _: i64) -> Result<u64, BridgeError> {
                    unreachable!()
                }
                async fn cancel_if_working(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: i64,
                ) -> Result<bool, BridgeError> {
                    unreachable!()
                }
                async fn put_node_checkpoint(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: &NodeId,
                    _: &str,
                    _: bool,
                    _: i64,
                ) -> Result<(), BridgeError> {
                    unreachable!()
                }
                async fn node_checkpoints(
                    &self,
                    _: &bridge_core::ids::TaskId,
                ) -> Result<Vec<(NodeId, String, bool, Option<UsageSnapshot>)>, BridgeError>
                {
                    unreachable!()
                }
                async fn claim_resume_attempt(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: u32,
                    _: i64,
                ) -> Result<ResumeClaim, BridgeError> {
                    unreachable!()
                }
                async fn record_node_started(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: &NodeId,
                    _: &OperationId,
                    _: i64,
                ) -> Result<i64, BridgeError> {
                    unreachable!()
                }
                async fn put_node_checkpoint_sequenced(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: &NodeId,
                    _: &OperationId,
                    _: &str,
                    _: bool,
                    _: i64,
                    _: Option<&UsageSnapshot>,
                ) -> Result<i64, BridgeError> {
                    unreachable!()
                }
                async fn set_terminal_sequenced(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: &OperationId,
                    _: TaskRecordStatus,
                    _: Option<&str>,
                    _: Option<&str>,
                    _: i64,
                ) -> Result<i64, BridgeError> {
                    unreachable!()
                }
                async fn journal_from(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: i64,
                ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
                    unreachable!()
                }
                async fn progress_snapshot(
                    &self,
                    _: &bridge_core::ids::TaskId,
                ) -> Result<TaskProgressSnapshot, BridgeError> {
                    unreachable!()
                }
                async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
                    unreachable!()
                }
            }

            for fail_transfer in [false, true] {
                let spec = review_fail_fast_spec(Readiness::Armed);
                let clock = Arc::new(PausedSchedulerClock(tokio::time::Instant::now()));
                let (mut backend, harness) = terminalization_backend(clock, 0);
                Arc::get_mut(&mut backend).unwrap().fail_transfer = fail_transfer;
                let signals = backend.scheduler.as_ref().unwrap().clone();
                let claude_entered = Arc::new(tokio::sync::Notify::new());
                let accounting = WorkflowAccountingInvocationV1::new(
                    AccountingV1::new(Arc::new(FailCodexStore {
                        claude_entered: claude_entered.clone(),
                    })),
                    AttemptIdentity::initial().unwrap(),
                    spec.graph.id.clone(),
                );
                let context = WorkflowDiagnosticContext::in_memory(WorkflowRunContext {
                    session_cwd: spec.requested_session_cwd.clone(),
                    make_rich_sink: Some(harness.clone()),
                    post_recording_exit_fault: Some(PostRecordingExitFaultForTest::SchedulerArmed(
                        false,
                    )),
                    ..Default::default()
                })
                .with_frozen_run_spec(spec.clone(), None)
                .unwrap()
                .with_accounting(accounting);
                let backend_ref = backend.clone();
                let task = tokio::spawn(async move {
                    WorkflowExecutor::new(Arc::new(SettlementRegistry {
                        backend: backend_ref,
                    }))
                    .run_with_diagnostic_context(
                        Arc::new(spec.graph.clone()),
                        "input".into(),
                        "err-drain-transfer".into(),
                        CancellationToken::new(),
                        context,
                    )
                    .collect::<Vec<_>>()
                    .await
                });

                soon(signals.other_entered.notified()).await;
                claude_entered.notify_waiters();
                soon(harness.cancel_started.notified()).await;
                assert_eq!(harness.cancel_calls.load(Ordering::SeqCst), 1);

                tokio::time::advance(std::time::Duration::from_millis(59_999)).await;
                tokio::task::yield_now().await;
                assert!(
                    !harness.flight.lock().unwrap().as_ref().unwrap().1,
                    "transfer must not happen before cleanup deadline"
                );
                assert!(
                    !task.is_finished(),
                    "error drain must wait for sibling cleanup until deadline"
                );

                tokio::time::advance(std::time::Duration::from_millis(1)).await;
                let events = soon(task).await.unwrap();
                assert_eq!(
                    harness.flight.lock().unwrap().as_ref().unwrap().1,
                    !fail_transfer,
                    "cleanup transfer must be confirmed iff transfer succeeded (fail_transfer={fail_transfer})"
                );
                assert!(
                    matches!(events.last(), Some(Err(BridgeError::StoreFailure))),
                    "primary StoreFailure must be emitted: {events:?}"
                );
                assert!(
                    !backend.settlements.lock().unwrap().is_empty(),
                    "workflow checkout must still settle (fail_transfer={fail_transfer})"
                );
            }
        }

        #[tokio::test(start_paused = true)]
        async fn error_drain_mixed_transfer_and_unscheduled_deadline_bound() {
            // Issue #195 Pass-2 regression:
            // (1) Mixed two-stuck-siblings run: `alpha` refuses cleanup transfer while
            //     `beta` confirms transfer in the same error drain. `beta` must transfer,
            //     keep its guard live through checkout settlement, and terminalize while
            //     `alpha` remains untransferred/pending and `StoreFailure` returns promptly.
            // (2) Non-`scheduler_active` legacy workflow: a sibling wedged in `cancel()`
            //     still hits the bounded `CLEANUP_TAIL_MS` deadline, settles checkouts,
            //     and returns `StoreFailure` instead of hanging indefinitely.
            use bridge_core::accounting::{AccountingV1, UsageAttemptV1};
            use bridge_core::harvest::{
                HarvestAuditBundleV1, HarvestAuditCommit, HarvestAuditStore,
                HarvestAuditStoreError, HarvestRawRecordV1, HarvestSanitizationDecisionV1,
            };
            use bridge_core::ids::AttemptIdentity;
            use bridge_core::task_store::{
                ResumeClaim, TaskProgressSnapshot, TaskRecord, TaskRecordStatus, TaskStore,
            };

            struct FailCodexWhenReady {
                ready: Arc<tokio::sync::Notify>,
            }
            #[async_trait::async_trait]
            impl HarvestAuditStore for FailCodexWhenReady {
                async fn commit_bundle(
                    &self,
                    _: HarvestRawRecordV1,
                    _: HarvestSanitizationDecisionV1,
                ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
                    unreachable!()
                }
                async fn get_by_audit_id(
                    &self,
                    _: &str,
                ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                    unreachable!()
                }
                async fn get_by_attempt_key(
                    &self,
                    _: &str,
                    _: &str,
                    _: u32,
                    _: &str,
                ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                    unreachable!()
                }
                async fn list_by_task_id(
                    &self,
                    _: &str,
                    _: Option<&str>,
                    _: u32,
                ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
                    unreachable!()
                }
            }
            #[async_trait::async_trait]
            impl TaskStore for FailCodexWhenReady {
                async fn start_usage_attempt_v1(
                    &self,
                    row: &UsageAttemptV1,
                ) -> Result<(), BridgeError> {
                    if row.attribution.node.as_deref() == Some("codex") {
                        self.ready.notified().await;
                        return Err(BridgeError::StoreFailure);
                    }
                    Ok(())
                }
                async fn update_usage_attempt_v1(
                    &self,
                    _: &str,
                    _: bool,
                    _: Option<UsageSnapshot>,
                    _: bool,
                ) -> Result<(), BridgeError> {
                    Ok(())
                }
                async fn create(&self, _: &TaskRecord) -> Result<(), BridgeError> {
                    unreachable!()
                }
                async fn set_terminal(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: TaskRecordStatus,
                    _: Option<&str>,
                    _: Option<&str>,
                    _: i64,
                ) -> Result<(), BridgeError> {
                    unreachable!()
                }
                async fn get(
                    &self,
                    _: &bridge_core::ids::TaskId,
                ) -> Result<Option<TaskRecord>, BridgeError> {
                    unreachable!()
                }
                async fn list(&self, _: usize) -> Result<Vec<TaskRecord>, BridgeError> {
                    unreachable!()
                }
                async fn sweep_interrupted(&self, _: i64) -> Result<u64, BridgeError> {
                    unreachable!()
                }
                async fn cancel_if_working(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: i64,
                ) -> Result<bool, BridgeError> {
                    unreachable!()
                }
                async fn put_node_checkpoint(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: &NodeId,
                    _: &str,
                    _: bool,
                    _: i64,
                ) -> Result<(), BridgeError> {
                    unreachable!()
                }
                async fn node_checkpoints(
                    &self,
                    _: &bridge_core::ids::TaskId,
                ) -> Result<Vec<(NodeId, String, bool, Option<UsageSnapshot>)>, BridgeError>
                {
                    unreachable!()
                }
                async fn claim_resume_attempt(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: u32,
                    _: i64,
                ) -> Result<ResumeClaim, BridgeError> {
                    unreachable!()
                }
                async fn record_node_started(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: &NodeId,
                    _: &OperationId,
                    _: i64,
                ) -> Result<i64, BridgeError> {
                    unreachable!()
                }
                async fn put_node_checkpoint_sequenced(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: &NodeId,
                    _: &OperationId,
                    _: &str,
                    _: bool,
                    _: i64,
                    _: Option<&UsageSnapshot>,
                ) -> Result<i64, BridgeError> {
                    unreachable!()
                }
                async fn set_terminal_sequenced(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: &OperationId,
                    _: TaskRecordStatus,
                    _: Option<&str>,
                    _: Option<&str>,
                    _: i64,
                ) -> Result<i64, BridgeError> {
                    unreachable!()
                }
                async fn journal_from(
                    &self,
                    _: &bridge_core::ids::TaskId,
                    _: i64,
                ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
                    unreachable!()
                }
                async fn progress_snapshot(
                    &self,
                    _: &bridge_core::ids::TaskId,
                ) -> Result<TaskProgressSnapshot, BridgeError> {
                    unreachable!()
                }
                async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
                    unreachable!()
                }
            }

            // (1) Mixed two stuck siblings: alpha refuses transfer, beta confirms transfer.
            {
                struct MixedBackend {
                    beta_harness: Arc<TerminalizationHarness>,
                    entered: AtomicUsize,
                    both_entered: tokio::sync::Notify,
                    cancels_started: AtomicUsize,
                    both_cancelling: tokio::sync::Notify,
                    block_alpha_preserve: AtomicBool,
                    alpha_preserve_started: tokio::sync::Notify,
                    alpha_cancel_dropped: Arc<AtomicBool>,
                    beta_cancel_dropped: Arc<AtomicBool>,
                    alpha_still_pending_at_settle: AtomicBool,
                    beta_terminalized_before_settle: AtomicBool,
                    beta_guard_live_at_settle: AtomicBool,
                    settlements: Mutex<Vec<String>>,
                }
                struct DropFlag(Arc<AtomicBool>);
                impl Drop for DropFlag {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                struct MixedRegistry(Arc<MixedBackend>);
                #[async_trait::async_trait]
                impl AgentRegistry for MixedRegistry {
                    async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                        Ok(Resolved {
                            entry: Arc::new(minimal_entry(id)),
                            backend: self.0.clone(),
                            lease: Box::new(NoopLease),
                        })
                    }
                    fn default_id(&self) -> AgentId {
                        AgentId::parse("codex").unwrap()
                    }
                    async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                        Ok(())
                    }
                    fn list(&self) -> Vec<AgentId> {
                        vec![]
                    }
                }
                #[async_trait::async_trait]
                impl AgentBackend for MixedBackend {
                    async fn configure_session(
                        &self,
                        session: &SessionId,
                        _spec: &SessionSpec,
                    ) -> Result<(), BridgeError> {
                        if session.as_str().contains("-beta-") {
                            self.beta_harness.attach(session);
                        }
                        Ok(())
                    }
                    async fn prompt(
                        &self,
                        session: &SessionId,
                        _parts: Vec<Part>,
                    ) -> Result<BackendStream, BridgeError> {
                        if session.as_str().contains("-alpha-")
                            || session.as_str().contains("-beta-")
                        {
                            if self.entered.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                                self.both_entered.notify_waiters();
                            }
                            return Ok(Box::pin(futures::stream::pending()));
                        }
                        Ok(Box::pin(tokio_stream::iter(vec![Ok(Update::done(
                            "end_turn",
                        ))])))
                    }
                    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
                        let flag = if session.as_str().contains("-alpha-") {
                            self.alpha_cancel_dropped.clone()
                        } else {
                            self.beta_harness.begin_cancel(session);
                            self.beta_cancel_dropped.clone()
                        };
                        let _drop_guard = DropFlag(flag);
                        if self.cancels_started.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                            self.both_cancelling.notify_waiters();
                        }
                        futures::future::pending::<()>().await;
                        Ok(())
                    }
                    async fn preserve_checkout_v1(
                        &self,
                        session: &SessionId,
                        _reason: CheckoutPreservationReasonV1,
                    ) -> CheckoutPreservationV1 {
                        if session.as_str().contains("-alpha-")
                            && self.block_alpha_preserve.load(Ordering::SeqCst)
                        {
                            // Simulate a contended custody lock on alpha: must not block
                            // beta's preservation/transfer or hang StoreFailure emission.
                            self.alpha_preserve_started.notify_one();
                            futures::future::pending::<()>().await;
                        }
                        CheckoutPreservationV1::Preserved
                    }
                    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
                        Ok(BackendResourceFlightV1::ProtectedV3)
                    }
                    fn transfer_cleanup_deadline_v1(
                        &self,
                        session: &SessionId,
                        reason: BoundedRecoveryReasonV1,
                    ) -> Result<CleanupDeadlineTransferV1, BridgeError> {
                        if session.as_str().contains("-alpha-") {
                            return Err(BridgeError::StoreFailure);
                        }
                        Ok(self.beta_harness.transfer(reason))
                    }
                    async fn settle_workflow_checkout_v1(
                        &self,
                        session: &SessionId,
                        _outcome: WorkflowCheckoutOutcomeV1,
                    ) -> CheckoutSettlementV1 {
                        if session.as_str().contains("-alpha-") {
                            self.alpha_still_pending_at_settle.store(
                                !self.alpha_cancel_dropped.load(Ordering::SeqCst),
                                Ordering::SeqCst,
                            );
                        }
                        if session.as_str().contains("-beta-") {
                            self.beta_terminalized_before_settle.store(
                                self.beta_cancel_dropped.load(Ordering::SeqCst),
                                Ordering::SeqCst,
                            );
                            // Prove beta's `CleanupDeadlineTransferV1` guard is still live
                            // in `retained_cleanup_transfers` (Arc strong_count >= 2: one in
                            // `beta_harness.flight`, one in the retained transfer guard).
                            let guard_live = self
                                .beta_harness
                                .flight
                                .lock()
                                .unwrap()
                                .as_ref()
                                .is_some_and(|(flight, transferred, _)| {
                                    *transferred && Arc::strong_count(flight) >= 2
                                });
                            self.beta_guard_live_at_settle
                                .store(guard_live, Ordering::SeqCst);
                        }
                        self.settlements
                            .lock()
                            .unwrap()
                            .push(session.as_str().to_owned());
                        CheckoutSettlementV1::NoCheckoutUnderCustody
                    }
                }

                let clock = Arc::new(PausedSchedulerClock(tokio::time::Instant::now()));
                let beta_harness = Arc::new(TerminalizationHarness {
                    clock: clock.clone(),
                    flight: Mutex::new(None),
                    cancel_release: tokio::sync::Notify::new(),
                    cancel_started: tokio::sync::Notify::new(),
                    cancel_calls: AtomicUsize::new(0),
                    cancel_completed: AtomicUsize::new(0),
                });
                let backend = Arc::new(MixedBackend {
                    beta_harness: beta_harness.clone(),
                    entered: AtomicUsize::new(0),
                    both_entered: tokio::sync::Notify::new(),
                    cancels_started: AtomicUsize::new(0),
                    both_cancelling: tokio::sync::Notify::new(),
                    block_alpha_preserve: AtomicBool::new(false),
                    alpha_preserve_started: tokio::sync::Notify::new(),
                    alpha_cancel_dropped: Arc::new(AtomicBool::new(false)),
                    beta_cancel_dropped: Arc::new(AtomicBool::new(false)),
                    alpha_still_pending_at_settle: AtomicBool::new(false),
                    beta_terminalized_before_settle: AtomicBool::new(false),
                    beta_guard_live_at_settle: AtomicBool::new(false),
                    settlements: Mutex::new(Vec::new()),
                });
                let graph = Arc::new(WorkflowGraph {
                    id: WorkflowId::parse("wf-mixed-195").unwrap(),
                    nodes: vec![
                        WorkflowNode {
                            model: None,
                            effort: None,
                            mode: None,
                            id: NodeId::parse("alpha").unwrap(),
                            agent: AgentId::parse("codex").unwrap(),
                            prompt_template: "{{input}}".into(),
                            inputs: vec![],
                            retry: None,
                            harvest_sanitization: None,
                        },
                        WorkflowNode {
                            model: None,
                            effort: None,
                            mode: None,
                            id: NodeId::parse("beta").unwrap(),
                            agent: AgentId::parse("codex").unwrap(),
                            prompt_template: "{{input}}".into(),
                            inputs: vec![],
                            retry: None,
                            harvest_sanitization: None,
                        },
                        WorkflowNode {
                            model: None,
                            effort: None,
                            mode: None,
                            id: NodeId::parse("codex").unwrap(),
                            agent: AgentId::parse("codex").unwrap(),
                            prompt_template: "{{input}}".into(),
                            inputs: vec![],
                            retry: None,
                            harvest_sanitization: None,
                        },
                        WorkflowNode {
                            model: None,
                            effort: None,
                            mode: None,
                            id: NodeId::parse("synth").unwrap(),
                            agent: AgentId::parse("codex").unwrap(),
                            prompt_template: "{{alpha}}{{beta}}{{codex}}".into(),
                            inputs: vec![
                                NodeId::parse("alpha").unwrap(),
                                NodeId::parse("beta").unwrap(),
                                NodeId::parse("codex").unwrap(),
                            ],
                            retry: None,
                            harvest_sanitization: None,
                        },
                    ],
                    panel: None,
                    controls: None,
                });
                let ready = Arc::new(tokio::sync::Notify::new());
                let accounting = WorkflowAccountingInvocationV1::new(
                    AccountingV1::new(Arc::new(FailCodexWhenReady {
                        ready: ready.clone(),
                    })),
                    AttemptIdentity::initial().unwrap(),
                    graph.id.clone(),
                );
                let context = WorkflowDiagnosticContext::in_memory(WorkflowRunContext {
                    make_rich_sink: Some(beta_harness.clone()),
                    ..Default::default()
                })
                .with_accounting(accounting);
                let backend_ref = backend.clone();
                let task = tokio::spawn(async move {
                    WorkflowExecutor::new(Arc::new(MixedRegistry(backend_ref)))
                        .run_with_diagnostic_context(
                            graph,
                            "input".into(),
                            "mixed-run".into(),
                            CancellationToken::new(),
                            context,
                        )
                        .collect::<Vec<_>>()
                        .await
                });

                soon(backend.both_entered.notified()).await;
                ready.notify_waiters();
                soon(backend.both_cancelling.notified()).await;
                backend.block_alpha_preserve.store(true, Ordering::SeqCst);

                tokio::time::advance(std::time::Duration::from_millis(59_999)).await;
                tokio::task::yield_now().await;
                assert!(!task.is_finished(), "must wait until cleanup deadline");

                tokio::time::advance(std::time::Duration::from_millis(1)).await;
                // Wait until alpha's contended `preserve_checkout_v1` is actually parked,
                // then advance past `POST_DEADLINE_CUSTODY_BOUND_MS` so alpha times out to
                // `Unknown` while beta completes preservation and confirms transfer.
                soon(backend.alpha_preserve_started.notified()).await;
                tokio::time::advance(std::time::Duration::from_millis(
                    POST_DEADLINE_CUSTODY_BOUND_MS,
                ))
                .await;
                let events = soon(task).await.unwrap();
                assert!(
                    matches!(events.last(), Some(Err(BridgeError::StoreFailure))),
                    "primary StoreFailure must return promptly on mixed transfer: {events:?}"
                );
                assert!(
                    beta_harness.flight.lock().unwrap().as_ref().unwrap().1,
                    "beta transfer must be confirmed even though alpha refused"
                );
                assert!(
                    backend
                        .beta_terminalized_before_settle
                        .load(Ordering::SeqCst),
                    "beta must terminalize after confirmed transfer before checkout settlement"
                );
                assert!(
                    backend.alpha_still_pending_at_settle.load(Ordering::SeqCst),
                    "alpha (transfer refused) must remain pending/unterminalized during checkout settlement"
                );
                assert!(
                    backend.beta_guard_live_at_settle.load(Ordering::SeqCst),
                    "beta's confirmed transfer must be live during checkout settlement"
                );
                let settled = backend.settlements.lock().unwrap().clone();
                assert!(
                    settled.iter().any(|s| s.contains("-alpha-"))
                        && settled.iter().any(|s| s.contains("-beta-")),
                    "both alpha and beta checkouts must settle: {settled:?}"
                );
            }

            // (2) Unscheduled legacy workflow (no frozen run spec, scheduler_active=false):
            // a sibling stalled in `cancel()` hits the bounded 60s cleanup tail instead of hanging.
            {
                struct LegacyStallBackend {
                    entered: tokio::sync::Notify,
                    cancel_started: tokio::sync::Notify,
                    settled: Mutex<Vec<String>>,
                }
                struct LegacyStallRegistry(Arc<LegacyStallBackend>);
                #[async_trait::async_trait]
                impl AgentRegistry for LegacyStallRegistry {
                    async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
                        Ok(Resolved {
                            entry: Arc::new(minimal_entry(id)),
                            backend: self.0.clone(),
                            lease: Box::new(NoopLease),
                        })
                    }
                    fn default_id(&self) -> AgentId {
                        AgentId::parse("codex").unwrap()
                    }
                    async fn apply(&self, _: RegistrySnapshot) -> Result<(), BridgeError> {
                        Ok(())
                    }
                    fn list(&self) -> Vec<AgentId> {
                        vec![]
                    }
                }
                #[async_trait::async_trait]
                impl AgentBackend for LegacyStallBackend {
                    async fn prompt(
                        &self,
                        session: &SessionId,
                        _parts: Vec<Part>,
                    ) -> Result<BackendStream, BridgeError> {
                        if session.as_str().contains("-stall-") {
                            self.entered.notify_waiters();
                            return Ok(Box::pin(futures::stream::pending()));
                        }
                        Ok(Box::pin(tokio_stream::iter(vec![Ok(Update::done(
                            "end_turn",
                        ))])))
                    }
                    async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                        self.cancel_started.notify_waiters();
                        futures::future::pending::<()>().await;
                        Ok(())
                    }
                    async fn settle_workflow_checkout_v1(
                        &self,
                        session: &SessionId,
                        _outcome: WorkflowCheckoutOutcomeV1,
                    ) -> CheckoutSettlementV1 {
                        self.settled
                            .lock()
                            .unwrap()
                            .push(session.as_str().to_owned());
                        CheckoutSettlementV1::NoCheckoutUnderCustody
                    }
                }

                let clock = Arc::new(PausedSchedulerClock(tokio::time::Instant::now()));
                let harness = Arc::new(TerminalizationHarness {
                    clock,
                    flight: Mutex::new(None),
                    cancel_release: tokio::sync::Notify::new(),
                    cancel_started: tokio::sync::Notify::new(),
                    cancel_calls: AtomicUsize::new(0),
                    cancel_completed: AtomicUsize::new(0),
                });
                let backend = Arc::new(LegacyStallBackend {
                    entered: tokio::sync::Notify::new(),
                    cancel_started: tokio::sync::Notify::new(),
                    settled: Mutex::new(Vec::new()),
                });
                let graph = Arc::new(WorkflowGraph {
                    id: WorkflowId::parse("wf-legacy-bound").unwrap(),
                    nodes: vec![
                        WorkflowNode {
                            model: None,
                            effort: None,
                            mode: None,
                            id: NodeId::parse("stall").unwrap(),
                            agent: AgentId::parse("codex").unwrap(),
                            prompt_template: "{{input}}".into(),
                            inputs: vec![],
                            retry: None,
                            harvest_sanitization: None,
                        },
                        WorkflowNode {
                            model: None,
                            effort: None,
                            mode: None,
                            id: NodeId::parse("codex").unwrap(),
                            agent: AgentId::parse("codex").unwrap(),
                            prompt_template: "{{input}}".into(),
                            inputs: vec![],
                            retry: None,
                            harvest_sanitization: None,
                        },
                        WorkflowNode {
                            model: None,
                            effort: None,
                            mode: None,
                            id: NodeId::parse("synth").unwrap(),
                            agent: AgentId::parse("codex").unwrap(),
                            prompt_template: "{{stall}}{{codex}}".into(),
                            inputs: vec![
                                NodeId::parse("stall").unwrap(),
                                NodeId::parse("codex").unwrap(),
                            ],
                            retry: None,
                            harvest_sanitization: None,
                        },
                    ],
                    panel: None,
                    controls: None,
                });
                let ready = Arc::new(tokio::sync::Notify::new());
                let accounting = WorkflowAccountingInvocationV1::new(
                    AccountingV1::new(Arc::new(FailCodexWhenReady {
                        ready: ready.clone(),
                    })),
                    AttemptIdentity::initial().unwrap(),
                    graph.id.clone(),
                );
                let context = WorkflowDiagnosticContext::in_memory(WorkflowRunContext {
                    make_rich_sink: Some(harness),
                    ..Default::default()
                })
                .with_accounting(accounting);
                let backend_ref = backend.clone();
                let task = tokio::spawn(async move {
                    WorkflowExecutor::new(Arc::new(LegacyStallRegistry(backend_ref)))
                        .run_with_diagnostic_context(
                            graph,
                            "input".into(),
                            "legacy-bound-run".into(),
                            CancellationToken::new(),
                            context,
                        )
                        .collect::<Vec<_>>()
                        .await
                });

                soon(backend.entered.notified()).await;
                ready.notify_waiters();
                soon(backend.cancel_started.notified()).await;

                tokio::time::advance(std::time::Duration::from_millis(59_999)).await;
                tokio::task::yield_now().await;
                assert!(
                    !task.is_finished(),
                    "legacy error drain must wait up to CLEANUP_TAIL_MS for sibling cleanup"
                );

                tokio::time::advance(std::time::Duration::from_millis(1)).await;
                let events = soon(task).await.unwrap();
                assert!(
                    matches!(events.last(), Some(Err(BridgeError::StoreFailure))),
                    "legacy error drain must bound wedged sibling and emit StoreFailure: {events:?}"
                );
                assert!(
                    backend
                        .settled
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|s| s.contains("-stall-")),
                    "wedged legacy sibling checkout must settle after deadline"
                );
            }
        }

        #[tokio::test(start_paused = true)]
        async fn cleanup_transfer_terminalizes_a_pending_sibling_once() {
            let (baseline_backend, baseline_harness, baseline_task) = spawn_terminalization!(
                review_fail_fast_spec(Readiness::Armed),
                CancellationToken::new(),
                1_000
            );
            release_barrier(&baseline_backend);
            soon(baseline_harness.cancel_started.notified()).await;
            baseline_harness.cancel_release.notify_waiters();
            let baseline = soon(baseline_task).await.unwrap();
            let baseline_root = terminal_json(&baseline, "codex").to_owned();
            let (backend, harness, task) = spawn_terminalization!(
                review_fail_fast_spec(Readiness::Armed),
                CancellationToken::new(),
                1_000
            );
            release_barrier(&backend);

            soon(harness.cancel_started.notified()).await;
            assert_eq!(harness.cancel_calls.load(Ordering::SeqCst), 1);
            tokio::time::advance(std::time::Duration::from_millis(59_999)).await;
            tokio::task::yield_now().await;
            assert!(!harness.flight.lock().unwrap().as_ref().unwrap().1);
            assert!(!task.is_finished());
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
            assert!(harness.flight.lock().unwrap().as_ref().unwrap().1);
            let events = tokio::time::timeout(std::time::Duration::from_millis(1), task)
                .await
                .expect("workflow stayed pending after successful cleanup-deadline transfer")
                .unwrap();

            assert_eq!(terminal_json(&events, "codex"), baseline_root);
            assert_eq!(terminal(&events, "codex").cleanup.duration_ms, 1_000);
            artifact(&events, CanceledPolicy, NotStartedPolicy, WfFailed, Xfer);
            assert_eq!(
                terminal(&events, "claude").cleanup,
                NodeCleanupV1 {
                    disposition: NodeCleanupDispositionV1::UnknownLegacy,
                    duration_ms: 60_000,
                }
            );
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    Ok(WorkflowEvent::CleanupObserved {
                        disposition: WorkflowCleanupDisposition::Unknown,
                        duration_ms: 61_000,
                    })
                )),
                "{events:#?}"
            );
            assert!(harness.flight.lock().unwrap().as_ref().unwrap().2);
            harness.cancel_release.notify_waiters();
            tokio::task::yield_now().await;
            assert_eq!(harness.cancel_completed.load(Ordering::SeqCst), 0);
        }

        #[tokio::test(start_paused = true)]
        async fn real_sibling_terminal_at_or_before_transfer_boundary_wins() {
            for exact_boundary in [false, true] {
                let (backend, harness, task) = spawn_terminalization!(
                    review_fail_fast_spec(Readiness::Armed),
                    CancellationToken::new(),
                    0
                );
                release_barrier(&backend);
                soon(harness.cancel_started.notified()).await;
                tokio::time::advance(std::time::Duration::from_millis(59_999)).await;
                harness.cancel_release.notify_waiters();
                if exact_boundary {
                    tokio::time::advance(std::time::Duration::from_millis(1)).await;
                }
                let events = soon(task).await.unwrap();
                assert!(!harness.flight.lock().unwrap().as_ref().unwrap().1);
                assert_eq!(harness.cancel_completed.load(Ordering::SeqCst), 1);
                artifact(&events, CanceledPolicy, NotStartedPolicy, WfFailed, Clean);
            }
        }

        #[tokio::test(start_paused = true)]
        async fn post_transfer_terminals_preserve_external_precedence_and_bounded_cutoff() {
            let cancel = CancellationToken::new();
            let (backend, harness, task) =
                spawn_terminalization!(review_fail_fast_spec(Readiness::Armed), cancel.clone(), 0);
            let signals = backend.scheduler.as_ref().unwrap().clone();
            soon(signals.barrier_entered.notified()).await;
            cancel.cancel();
            signals.barrier_gate.notify_one();
            soon(harness.cancel_started.notified()).await;
            tokio::time::advance(std::time::Duration::from_millis(60_000)).await;
            let ev = soon(task).await.unwrap();
            artifact(&ev, CanceledWorkflow, CanceledWorkflow, WfCanceled, Xfer);

            let graph = review_fail_fast_spec(Readiness::Armed).graph.clone();
            let spec = fanout_spec(graph, FanOutPolicyV1::BoundedIndependent, Readiness::Armed);
            let cutoff = spec.controls.effective_work_cutoff_ms();
            let (backend, harness, task) =
                spawn_terminalization!(spec, CancellationToken::new(), 0);
            let signals = backend.scheduler.as_ref().unwrap().clone();
            release_barrier(&backend);
            soon(signals.other_entered.notified()).await;
            tokio::time::advance(std::time::Duration::from_millis(cutoff - 1)).await;
            tokio::task::yield_now().await;
            assert_eq!(harness.cancel_calls.load(Ordering::SeqCst), 0);
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            soon(harness.cancel_started.notified()).await;
            tokio::time::advance(std::time::Duration::from_millis(60_000)).await;
            let events = soon(task).await.unwrap();
            artifact(&events, CanceledPolicy, NotStartedPolicy, WfFailed, Xfer);
        }

        #[tokio::test]
        async fn disarmed_external_root_cancel_marks_running_and_descendants_workflow_canceled() {
            let signals = Arc::new(SchedulerSignals {
                gate_failure: Some(false),
                hold_cancel: true,
                ..Default::default()
            });
            let backend = Arc::new(SettlementBackend {
                scheduler: Some(signals.clone()),
                ..Default::default()
            });
            let cancel = CancellationToken::new();
            let spec = review_fail_fast_spec(Readiness::Disarmed);
            assert_eq!(spec.controls.deadline_activation, ManualOnlyR2f1a);
            let task = tokio::spawn(collect_scheduler_with_spec(
                spec,
                backend,
                cancel.clone(),
                Arc::new(|_| Box::pin(async { PolicyTriggerBarrierResultV1::PrimaryFailed })),
                None,
            ));
            soon(signals.other_entered.notified()).await;
            cancel.cancel();
            soon(signals.cancel_seen.notified()).await;
            signals.cancel_gate.notify_waiters();
            let events = soon(task).await.unwrap();
            assert_exact_primaries(
                &events,
                &[
                    ("claude", CanceledWorkflow),
                    ("codex", NodePrimaryDispositionV1::Completed),
                    ("synth", CanceledWorkflow),
                ],
            );
        }

        #[tokio::test]
        async fn external_root_cancel_during_empty_passive_barrier_marks_downstream_workflow_canceled(
        ) {
            let signals = Arc::new(SchedulerSignals::default());
            let backend = Arc::new(SettlementBackend {
                fail_prompt_for: Some("first"),
                scheduler: Some(signals.clone()),
                ..Default::default()
            });
            let barrier: PolicyTriggerBarrier = Arc::new({
                let signals = signals.clone();
                move |_| {
                    let signals = signals.clone();
                    Box::pin(async move {
                        signals.barrier_entered.notify_one();
                        signals.barrier_gate.notified().await;
                        PolicyTriggerBarrierResultV1::PrimaryFailed
                    })
                }
            });
            let cancel = CancellationToken::new();
            let task = tokio::spawn(collect_scheduler_with_spec(
                fail_fast_spec((*settlement_graph("synth")).clone(), Readiness::Armed),
                backend,
                cancel.clone(),
                barrier,
                Some(PostRecordingExitFaultForTest::SchedulerArmed(false)),
            ));
            soon(signals.barrier_entered.notified()).await;
            cancel.cancel();
            signals.barrier_gate.notify_one();
            let events = soon(task).await.unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, Ok(WorkflowEvent::NodeStarted { .. })))
                    .count(),
                1,
            );
            assert_exact_primaries(&events, &[("first", Failed), ("synth", CanceledWorkflow)]);
        }

        #[tokio::test]
        async fn passive_external_cancellation_precedes_later_policy() {
            let events = cancellation_order(CancellationOrder::WorkflowThenPolicy).await;
            assert_eq!(primary(&events, "codex"), Failed);
            assert_eq!(primary(&events, "claude"), CanceledWorkflow);
            assert_eq!(primary(&events, "synth"), CanceledWorkflow);
        }

        #[tokio::test]
        async fn policy_global_drain_keeps_unscheduled_node_policy_stopped() {
            let events = cancellation_order(CancellationOrder::PolicyOnly).await;
            assert_eq!(primary(&events, "codex"), Failed);
            assert_eq!(primary(&events, "claude"), CanceledPolicy);
            assert_eq!(primary(&events, "synth"), NotStartedPolicy);
        }

        #[tokio::test]
        async fn passive_acknowledgement_external_cancel_records_workflow_provenance() {
            let backend = Arc::new(SettlementBackend {
                fail_prompt_for: Some("first"),
                ..Default::default()
            });
            let events = soon(collect_scheduler_with_spec(
                fail_fast_spec((*settlement_graph("synth")).clone(), Readiness::Disarmed),
                backend,
                CancellationToken::new(),
                Arc::new(|_| Box::pin(async { PolicyTriggerBarrierResultV1::PrimaryFailed })),
                Some(PostRecordingExitFaultForTest::AcknowledgementExternalCancel(false)),
            ))
            .await;

            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, Ok(WorkflowEvent::NodeStarted { .. })))
                    .count(),
                1,
            );
            assert_exact_primaries(&events, &[("first", Failed), ("synth", CanceledWorkflow)]);
        }

        #[tokio::test]
        async fn active_acknowledgement_external_cancel_records_workflow_provenance() {
            let signals = Arc::new(SchedulerSignals {
                gate_failure: Some(false),
                hold_cancel: true,
                ..Default::default()
            });
            let backend = Arc::new(SettlementBackend {
                fail_prompt_for: Some("codex"),
                scheduler: Some(signals.clone()),
                ..Default::default()
            });
            let task = tokio::spawn(collect_scheduler(
                backend,
                CancellationToken::new(),
                Arc::new(|_| Box::pin(async { PolicyTriggerBarrierResultV1::PrimaryFailed })),
                Some(PostRecordingExitFaultForTest::AcknowledgementExternalCancel(true)),
            ));

            soon(signals.cancel_seen.notified()).await;
            assert!(!task.is_finished());
            signals.cancel_gate.notify_waiters();
            let events = soon(task).await.unwrap();

            assert_exact_primaries(
                &events,
                &[
                    ("codex", Failed),
                    ("claude", CanceledWorkflow),
                    ("synth", CanceledWorkflow),
                ],
            );
        }

        #[tokio::test]
        async fn cancellation_primary_is_the_first_scheduler_cause() {
            let events = cancellation_order(CancellationOrder::PolicyThenWorkflow).await;
            assert_eq!(primary(&events, "codex"), Failed);
            assert_eq!(primary(&events, "claude"), CanceledPolicy);
            assert_eq!(primary(&events, "synth"), CanceledWorkflow);

            let cancel = CancellationToken::new();
            cancel.cancel();
            let events = collect_scheduler(
                backend(None),
                cancel,
                Arc::new(|_| Box::pin(async { PolicyTriggerBarrierResultV1::PrimaryFailed })),
                Some(PostRecordingExitFaultForTest::SchedulerArmed(false)),
            )
            .await;
            assert_eq!(primary(&events, "codex"), CanceledWorkflow);
            assert_eq!(primary(&events, "claude"), CanceledWorkflow);
            assert_eq!(primary(&events, "synth"), CanceledWorkflow);
        }

        #[tokio::test]
        async fn active_armed_wait_path_polls_once_then_parks() {
            let polls = Arc::new(AtomicUsize::new(0));
            let mut waiting = Box::pin(mux(8, polls.clone()));
            assert!(futures::poll!(&mut waiting).is_pending());
            assert_eq!(polls.load(Ordering::SeqCst), 1);
        }
    }
}

#[cfg(test)]
mod observability_tests {
    use super::*;
    use crate::executor::tests::{FakeRegistry, Rec as PromptRec};
    use crate::graph::{RetryPolicy, WorkflowGraph, WorkflowNode};
    use bridge_core::domain::Part;
    use bridge_core::error::BridgeError;
    use bridge_core::harvest::NoopHarvestAuditStore;
    use bridge_core::ids::{AgentId, SessionId};
    use bridge_core::orch::UsageSnapshot;
    use bridge_core::ports::{
        AgentBackend, AgentRegistry, BackendStream, FailureClass, Lease, ObsEvent, Observer,
        Resolved, TurnOutcome, Update,
    };
    use futures::StreamExt;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct Rec(Mutex<Vec<&'static str>>);
    impl Observer for Rec {
        fn record(&self, e: &ObsEvent<'_>) {
            let tag = match e {
                ObsEvent::NodeStarted { .. } => "node_started",
                ObsEvent::TurnStarted { .. } => "turn_started",
                ObsEvent::UsageFinalized { .. } => "usage",
                ObsEvent::TurnFinished { .. } => "turn_finished",
                ObsEvent::NodeFinished { .. } => "node_finished",
                _ => return,
            };
            self.0.lock().unwrap().push(tag);
        }
    }

    struct UsageBackend;
    #[async_trait::async_trait]
    impl AgentBackend for UsageBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, bridge_core::error::BridgeError> {
            let updates = vec![
                Ok(Update::Usage(UsageSnapshot {
                    used: Some(1),
                    size: Some(100),
                    cost: None,
                    terminal: None,
                    at_ms: 0,
                })),
                Ok(Update::Text("usage-only-text".into())),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ];
            Ok(Box::pin(tokio_stream::iter(updates)))
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), bridge_core::error::BridgeError> {
            Ok(())
        }
    }
    struct NoopLease2;
    impl Lease for NoopLease2 {}
    struct UsageRegistry;
    #[async_trait::async_trait]
    impl AgentRegistry for UsageRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, bridge_core::error::BridgeError> {
            use bridge_core::domain::{AgentEntry, AgentKind};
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
                backend: Arc::new(UsageBackend),
                lease: Box::new(NoopLease2),
            })
        }
        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }
        async fn apply(
            &self,
            _: bridge_core::domain::RegistrySnapshot,
        ) -> Result<(), bridge_core::error::BridgeError> {
            Ok(())
        }
        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    #[tokio::test]
    async fn workflow_node_emits_lifecycle_around_usage() {
        let rec = Arc::new(Rec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: Some("prompt/workflow".to_string()),
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let graph = Arc::new(WorkflowGraph {
            id: bridge_core::ids::WorkflowId::parse("wf").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: bridge_core::ids::NodeId::parse("n").unwrap(),
                agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".to_string(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        });
        let exec = WorkflowExecutor::new(Arc::new(UsageRegistry));
        let mut stream = exec.run_with_context(
            graph,
            "input".into(),
            "task-1".into(),
            CancellationToken::new(),
            ctx,
        );
        while stream.next().await.is_some() {}
        let tags = rec.0.lock().unwrap().clone();
        assert_eq!(
            tags,
            vec![
                "node_started",
                "turn_started",
                "turn_finished",
                "usage",
                "node_finished"
            ]
        );
    }

    // ---------------------------------------------------------------------------
    // Helpers shared by the remaining tests
    // ---------------------------------------------------------------------------

    /// Detailed recording observer: captures per-event structs so tests can
    /// inspect outcome and ttft values, not just tag order.
    #[derive(Default, Clone)]
    struct DetailedRec {
        events: Arc<Mutex<Vec<DetailedEvt>>>,
    }
    #[derive(Debug, Clone)]
    enum DetailedEvt {
        NodeStarted,
        TurnStarted,
        TurnFinished {
            outcome: TurnOutcome,
            ttft: Option<std::time::Duration>,
        },
        NodeFinished(TurnOutcome),
    }
    impl Observer for DetailedRec {
        fn record(&self, e: &ObsEvent<'_>) {
            let ev = match e {
                ObsEvent::NodeStarted { .. } => DetailedEvt::NodeStarted,
                ObsEvent::TurnStarted { .. } => DetailedEvt::TurnStarted,
                ObsEvent::TurnFinished { outcome, ttft, .. } => DetailedEvt::TurnFinished {
                    outcome: (*outcome).clone(),
                    ttft: *ttft,
                },
                ObsEvent::NodeFinished { outcome, .. } => {
                    DetailedEvt::NodeFinished((*outcome).clone())
                }
                _ => return,
            };
            self.events.lock().unwrap().push(ev);
        }
    }

    /// A no-op `NodeTurnCleanup` for warm-path tests.
    struct NoopCleanup;
    #[async_trait::async_trait]
    impl NodeTurnCleanup for NoopCleanup {
        async fn on_exit(self: Box<Self>, _: NodeTurnExit) {}
    }

    /// Backend that emits `Update::Text(text)` then `Update::Done`.
    struct TextBackend(String);
    #[async_trait::async_trait]
    impl AgentBackend for TextBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let t = self.0.clone();
            let updates = vec![
                Ok(Update::Text(t)),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ];
            Ok(Box::pin(tokio_stream::iter(updates)))
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct TextLease;
    impl Lease for TextLease {}

    fn make_single_node_graph() -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: bridge_core::ids::WorkflowId::parse("wf").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: bridge_core::ids::NodeId::parse("n").unwrap(),
                agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".to_string(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        })
    }

    fn make_retry_node_graph(policy: RetryPolicy) -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: bridge_core::ids::WorkflowId::parse("wf").unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: bridge_core::ids::NodeId::parse("n").unwrap(),
                agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".to_string(),
                inputs: vec![],
                retry: Some(policy),
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        })
    }

    // ---------------------------------------------------------------------------
    // Test 1: warm dispatcher path emits full ordered lifecycle
    // ---------------------------------------------------------------------------

    struct TextDispatcher(String);
    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for TextDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            Ok(NodeTurn {
                selection: None,
                backend: Arc::new(TextBackend(self.0.clone())),
                session: SessionId::parse("warm-sess").unwrap(),
                seed: None,
                cleanup: Box::new(NoopCleanup),
            })
        }
    }

    #[tokio::test]
    async fn warm_path_emits_full_lifecycle() {
        let rec = Arc::new(DetailedRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(UsageRegistry));
        let mut stream = exec.run_with_context_and_dispatcher(
            make_single_node_graph(),
            "inp".into(),
            "run1".into(),
            CancellationToken::new(),
            ctx,
            Arc::new(TextDispatcher("hello".into())),
        );
        while stream.next().await.is_some() {}

        let evs = rec.events.lock().unwrap().clone();
        assert_eq!(evs.len(), 4, "expected 4 lifecycle events, got: {evs:?}");
        assert!(matches!(evs[0], DetailedEvt::NodeStarted), "evs[0]={evs:?}");
        assert!(matches!(evs[1], DetailedEvt::TurnStarted), "evs[1]={evs:?}");
        assert!(
            matches!(
                evs[2],
                DetailedEvt::TurnFinished {
                    outcome: TurnOutcome::Success,
                    ..
                }
            ),
            "evs[2]={evs:?}"
        );
        assert!(
            matches!(evs[3], DetailedEvt::NodeFinished(TurnOutcome::Success)),
            "evs[3]={evs:?}"
        );
    }

    struct EmptyThenTextBackend {
        text: Option<String>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for EmptyThenTextBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let mut updates = Vec::new();
            if let Some(text) = &self.text {
                updates.push(Ok(Update::Text(text.clone())));
            }
            updates.push(Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }));
            Ok(Box::pin(tokio_stream::iter(updates)))
        }

        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct RecordingCleanup {
        exits: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl NodeTurnCleanup for RecordingCleanup {
        async fn on_exit(self: Box<Self>, exit: NodeTurnExit) {
            let label = match exit {
                NodeTurnExit::Normal => "normal".to_string(),
                NodeTurnExit::Canceled => "canceled".to_string(),
                NodeTurnExit::Error(error) => format!("error:{error:?}"),
            };
            self.exits.lock().unwrap().push(label);
        }
    }

    #[derive(Default)]
    struct EmptyThenTextDispatcher {
        checkouts: Arc<AtomicUsize>,
        exits: Arc<Mutex<Vec<String>>>,
        recover_on_retry: bool,
    }

    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for EmptyThenTextDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            let checkout = self.checkouts.fetch_add(1, Ordering::SeqCst) + 1;
            let text = if checkout == 1 || !self.recover_on_retry {
                None
            } else {
                Some("warm-retried".to_string())
            };
            Ok(NodeTurn {
                selection: None,
                backend: Arc::new(EmptyThenTextBackend { text }),
                session: SessionId::parse(format!("warm-empty-retry-{checkout}")).unwrap(),
                seed: None,
                cleanup: Box::new(RecordingCleanup {
                    exits: self.exits.clone(),
                }),
            })
        }
    }

    #[tokio::test]
    async fn dispatcher_empty_final_fails_without_replaying_in_a_fresh_checkout() {
        let rec = Arc::new(DetailedRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec,
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let dispatcher = Arc::new(EmptyThenTextDispatcher {
            recover_on_retry: true,
            ..Default::default()
        });
        let exec = WorkflowExecutor::new(Arc::new(UsageRegistry));
        let events = exec
            .run_with_context_and_dispatcher(
                make_single_node_graph(),
                "inp".into(),
                "run-empty-warm".into(),
                CancellationToken::new(),
                ctx,
                dispatcher.clone(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output) = events
            .iter()
            .find_map(|event| match event {
                WorkflowEvent::NodeFinished { ok, output, .. } => Some((*ok, output.clone())),
                _ => None,
            })
            .expect("node finished");
        assert!(
            !ok,
            "accepted dispatcher empty final must not replay: {output}"
        );
        assert!(output.contains("EmptyFinal"), "{output}");
        assert_eq!(dispatcher.checkouts.load(Ordering::SeqCst), 1);
        let exits = dispatcher.exits.lock().unwrap().clone();
        assert_eq!(exits, vec!["error:EmptyFinal".to_string()]);
    }

    #[tokio::test]
    async fn dispatcher_empty_final_stays_single_attempt_when_recovery_is_unavailable() {
        let dispatcher = Arc::new(EmptyThenTextDispatcher::default());
        let events = WorkflowExecutor::new(Arc::new(UsageRegistry))
            .run_with_context_and_dispatcher(
                make_single_node_graph(),
                "inp".into(),
                "run-twin-empty-warm".into(),
                CancellationToken::new(),
                WorkflowRunContext::default(),
                dispatcher.clone(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|event| event.unwrap())
            .collect::<Vec<_>>();

        let (ok, output) = events
            .iter()
            .find_map(|event| match event {
                WorkflowEvent::NodeFinished { ok, output, .. } => Some((*ok, output.clone())),
                _ => None,
            })
            .expect("node finished");
        assert!(!ok, "accepted empty final cannot succeed: {output}");
        assert!(output.contains("EmptyFinal"), "{output}");
        assert_eq!(dispatcher.checkouts.load(Ordering::SeqCst), 1);
        assert_eq!(
            dispatcher.exits.lock().unwrap().as_slice(),
            ["error:EmptyFinal"]
        );
    }

    // ---------------------------------------------------------------------------
    // Test 2: cold path TurnFinished.ttft is Some when text is emitted
    // ---------------------------------------------------------------------------

    struct TextRegistry;
    #[async_trait::async_trait]
    impl AgentRegistry for TextRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            use bridge_core::domain::{AgentEntry, AgentKind};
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
                backend: Arc::new(TextBackend("hello".into())),
                lease: Box::new(TextLease),
            })
        }
        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }
        async fn apply(&self, _: bridge_core::domain::RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }
        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    #[tokio::test]
    async fn cold_path_ttft_some_when_text_emitted() {
        let rec = Arc::new(DetailedRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(TextRegistry));
        let mut stream = exec.run_with_context(
            make_single_node_graph(),
            "inp".into(),
            "run2".into(),
            CancellationToken::new(),
            ctx,
        );
        while stream.next().await.is_some() {}

        let evs = rec.events.lock().unwrap().clone();
        let turn_finished = evs
            .iter()
            .find(|e| matches!(e, DetailedEvt::TurnFinished { .. }));
        let ttft = match turn_finished {
            Some(DetailedEvt::TurnFinished { ttft, .. }) => *ttft,
            _ => panic!("no TurnFinished event found in {evs:?}"),
        };
        assert!(
            ttft.is_some(),
            "expected ttft=Some(..) when backend emits text, got None"
        );
    }

    // ---------------------------------------------------------------------------
    // Test 3: fatal AgentTimedOut → TurnFinished outcome = Failed(TimedOut)
    // ---------------------------------------------------------------------------

    struct TimedOutBackend;
    #[async_trait::async_trait]
    impl AgentBackend for TimedOutBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            Err(BridgeError::AgentTimedOut)
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct TimedOutRegistry;
    #[async_trait::async_trait]
    impl AgentRegistry for TimedOutRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            use bridge_core::domain::{AgentEntry, AgentKind};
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
                backend: Arc::new(TimedOutBackend),
                lease: Box::new(NoopLease2),
            })
        }
        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }
        async fn apply(&self, _: bridge_core::domain::RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }
        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    #[tokio::test]
    async fn fatal_timedout_produces_failed_timed_out_class() {
        let rec = Arc::new(DetailedRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        // No retry → AgentTimedOut is fatal on the only attempt.
        let exec = WorkflowExecutor::new(Arc::new(TimedOutRegistry));
        let mut stream = exec.run_with_context(
            make_single_node_graph(),
            "inp".into(),
            "run3".into(),
            CancellationToken::new(),
            ctx,
        );
        while stream.next().await.is_some() {}

        let evs = rec.events.lock().unwrap().clone();
        let turn_finished = evs
            .iter()
            .find(|e| matches!(e, DetailedEvt::TurnFinished { .. }));
        match turn_finished {
            Some(DetailedEvt::TurnFinished {
                outcome: TurnOutcome::Failed(FailureClass::TimedOut),
                ..
            }) => {}
            other => panic!("expected TurnFinished(Failed(TimedOut)), got {other:?}"),
        }
    }

    // ---------------------------------------------------------------------------
    // Test 4: retry path — exactly 1 NodeStarted / 1 NodeFinished, 2 each TurnStarted / TurnFinished
    // ---------------------------------------------------------------------------

    /// Backend that fails with AgentTimedOut (transient) on the first `prompt` call,
    /// then succeeds with a text response on subsequent calls.
    struct FailOnceThenTextBackend {
        calls: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl AgentBackend for FailOnceThenTextBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Err(BridgeError::AgentTimedOut);
            }
            let updates = vec![
                Ok(Update::Text("ok".into())),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ];
            Ok(Box::pin(tokio_stream::iter(updates)))
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct FailOnceThenTextRegistry {
        calls: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl AgentRegistry for FailOnceThenTextRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            use bridge_core::domain::{AgentEntry, AgentKind};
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
                backend: Arc::new(FailOnceThenTextBackend {
                    calls: self.calls.clone(),
                }),
                lease: Box::new(NoopLease2),
            })
        }
        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }
        async fn apply(&self, _: bridge_core::domain::RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }
        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    #[tokio::test]
    async fn retry_emits_node_started_once_node_finished_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let rec = Arc::new(DetailedRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(FailOnceThenTextRegistry { calls }));
        // 2 attempts, 0ms backoff so the test doesn't sleep.
        let graph = make_retry_node_graph(RetryPolicy {
            max_attempts: 2,
            backoff_ms: 0,
            backoff_cap_ms: Some(0),
        });
        let mut stream = exec.run_with_context(
            graph,
            "inp".into(),
            "run4".into(),
            CancellationToken::new(),
            ctx,
        );
        while stream.next().await.is_some() {}

        let evs = rec.events.lock().unwrap().clone();
        let node_started = evs
            .iter()
            .filter(|e| matches!(e, DetailedEvt::NodeStarted))
            .count();
        let node_finished = evs
            .iter()
            .filter(|e| matches!(e, DetailedEvt::NodeFinished(..)))
            .count();
        let turn_started = evs
            .iter()
            .filter(|e| matches!(e, DetailedEvt::TurnStarted))
            .count();
        let turn_finished = evs
            .iter()
            .filter(|e| matches!(e, DetailedEvt::TurnFinished { .. }))
            .count();

        assert_eq!(node_started, 1, "expected 1 NodeStarted; events: {evs:?}");
        assert_eq!(node_finished, 1, "expected 1 NodeFinished; events: {evs:?}");
        assert_eq!(
            turn_started, 2,
            "expected 2 TurnStarted (one per attempt); events: {evs:?}"
        );
        assert_eq!(
            turn_finished, 2,
            "expected 2 TurnFinished (one per attempt); events: {evs:?}"
        );
        // Final node outcome should be success (second attempt succeeded).
        assert!(
            matches!(
                evs.last(),
                Some(DetailedEvt::NodeFinished(TurnOutcome::Success))
            ),
            "expected final NodeFinished(Success); events: {evs:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Test 5: TurnFinished emitted BEFORE UsageFinalized on both warm and cold paths
    // ---------------------------------------------------------------------------

    #[derive(Default)]
    struct OrderRec(Mutex<Vec<&'static str>>);
    impl Observer for OrderRec {
        fn record(&self, e: &ObsEvent<'_>) {
            let tag = match e {
                ObsEvent::TurnFinished { .. } => "turn_finished",
                ObsEvent::UsageFinalized { .. } => "usage_finalized",
                _ => return,
            };
            self.0.lock().unwrap().push(tag);
        }
    }

    #[derive(Default)]
    struct UsageFinalRec(Mutex<Vec<bool>>);
    impl Observer for UsageFinalRec {
        fn record(&self, e: &ObsEvent<'_>) {
            if let ObsEvent::UsageFinalized { usage, fin, .. } = e {
                if *fin == UsageFinalization::TurnFinal {
                    self.0.lock().unwrap().push(usage.is_some());
                }
            }
        }
    }

    #[derive(Default)]
    struct PromptOpenFinalizationRec(Mutex<Vec<&'static str>>);
    impl Observer for PromptOpenFinalizationRec {
        fn record(&self, e: &ObsEvent<'_>) {
            let tag = match e {
                ObsEvent::TurnFinished { .. } => "turn_finished",
                ObsEvent::UsageFinalized {
                    usage: None,
                    fin: UsageFinalization::TurnFinal,
                    ..
                } => "no_usage_finalized",
                ObsEvent::UsageFinalized { .. } => "unexpected_usage_finalization",
                ObsEvent::NodeFinished { .. } => "node_finished",
                _ => return,
            };
            self.0.lock().unwrap().push(tag);
        }
    }

    struct NoUsageIdleBackend;
    #[async_trait::async_trait]
    impl AgentBackend for NoUsageIdleBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            Ok(Box::pin(futures::stream::pending::<
                Result<Update, BridgeError>,
            >()))
        }

        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct NoUsageIdleRegistry;
    #[async_trait::async_trait]
    impl AgentRegistry for NoUsageIdleRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            Ok(Resolved {
                entry: Arc::new(super::tests::minimal_entry(id)),
                backend: Arc::new(NoUsageIdleBackend),
                lease: Box::new(NoopLease2),
            })
        }
        fn default_id(&self) -> AgentId {
            AgentId::parse("codex").unwrap()
        }
        async fn apply(&self, _: bridge_core::domain::RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }
        fn list(&self) -> Vec<AgentId> {
            vec![]
        }
    }

    #[derive(Default)]
    struct StartAndUsageFinalRec {
        started: AtomicUsize,
        usages: Mutex<Vec<bool>>,
    }
    impl Observer for StartAndUsageFinalRec {
        fn record(&self, e: &ObsEvent<'_>) {
            match e {
                ObsEvent::TurnStarted { .. } => {
                    self.started.fetch_add(1, Ordering::SeqCst);
                }
                ObsEvent::UsageFinalized { usage, fin, .. }
                    if *fin == UsageFinalization::TurnFinal =>
                {
                    self.usages.lock().unwrap().push(usage.is_some());
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn workflow_success_without_usage_emits_explicit_no_usage() {
        let rec = Arc::new(UsageFinalRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(TextRegistry));
        let mut stream = exec.run_with_context(
            make_single_node_graph(),
            "inp".into(),
            "run-no-usage-success".into(),
            CancellationToken::new(),
            ctx,
        );
        while stream.next().await.is_some() {}

        let events = rec.0.lock().unwrap().clone();
        assert_eq!(events, vec![false]);
    }

    #[tokio::test]
    async fn workflow_failure_without_usage_emits_explicit_no_usage() {
        let rec = Arc::new(UsageFinalRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(TimedOutRegistry));
        let mut stream = exec.run_with_context(
            make_single_node_graph(),
            "inp".into(),
            "run-no-usage-failure".into(),
            CancellationToken::new(),
            ctx,
        );
        while stream.next().await.is_some() {}

        let events = rec.0.lock().unwrap().clone();
        assert_eq!(events, vec![false]);
    }

    #[tokio::test]
    async fn workflow_cancel_without_usage_emits_explicit_no_usage() {
        let rec = Arc::new(StartAndUsageFinalRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let token = CancellationToken::new();
        let exec = WorkflowExecutor::new(Arc::new(NoUsageIdleRegistry));
        let mut stream = exec.run_with_context(
            make_single_node_graph(),
            "inp".into(),
            "run-no-usage-cancel".into(),
            token.clone(),
            ctx,
        );
        let drain = tokio::spawn(async move { while stream.next().await.is_some() {} });

        for _ in 0..1000 {
            if rec.started.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(rec.started.load(Ordering::SeqCst), 1);
        token.cancel();
        drain.await.unwrap();

        let events = rec.usages.lock().unwrap().clone();
        assert_eq!(events, vec![false]);
    }

    #[tokio::test]
    async fn turn_finished_emitted_before_usage_finalized_cold_path() {
        let rec = Arc::new(OrderRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(UsageRegistry));
        let mut stream = exec.run_with_context(
            make_single_node_graph(),
            "inp".into(),
            "run-order-cold".into(),
            CancellationToken::new(),
            ctx,
        );
        while stream.next().await.is_some() {}
        let tags = rec.0.lock().unwrap().clone();
        assert_eq!(
            tags,
            vec!["turn_finished", "usage_finalized"],
            "TurnFinished must precede UsageFinalized; got: {tags:?}"
        );
    }

    struct UsageDispatcher;
    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for UsageDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            Ok(NodeTurn {
                selection: None,
                backend: Arc::new(UsageBackend),
                session: SessionId::parse("warm-usage-sess").unwrap(),
                seed: None,
                cleanup: Box::new(NoopCleanup),
            })
        }
    }

    #[tokio::test]
    async fn turn_finished_emitted_before_usage_finalized_warm_path() {
        let rec = Arc::new(OrderRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(UsageRegistry));
        let mut stream = exec.run_with_context_and_dispatcher(
            make_single_node_graph(),
            "inp".into(),
            "run-order-warm".into(),
            CancellationToken::new(),
            ctx,
            Arc::new(UsageDispatcher),
        );
        while stream.next().await.is_some() {}
        let tags = rec.0.lock().unwrap().clone();
        assert_eq!(
            tags,
            vec!["turn_finished", "usage_finalized"],
            "TurnFinished must precede UsageFinalized on warm path; got: {tags:?}"
        );
    }

    #[derive(Default)]
    struct PromptOpenRichSink {
        events: AtomicUsize,
        flushes: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl bridge_core::ports::RichEventSink for PromptOpenRichSink {
        fn record(&self, _kind: bridge_core::orch::OrchEventKind) {
            self.events.fetch_add(1, Ordering::SeqCst);
        }

        async fn flush(&self) -> Result<(), BridgeError> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct PromptOpenRichFactory {
        sink: Arc<PromptOpenRichSink>,
    }

    impl bridge_core::ports::RichEventSinkFactory for PromptOpenRichFactory {
        fn make(
            &self,
            _node: &bridge_core::ids::NodeId,
        ) -> Arc<dyn bridge_core::ports::RichEventSink> {
            self.sink.clone()
        }
    }

    struct SlowPromptOpenDispatcher {
        rich_recorded: Arc<tokio::sync::Notify>,
    }
    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for SlowPromptOpenDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            struct SlowPromptOpenBackend {
                rich_recorded: Arc<tokio::sync::Notify>,
            }
            #[async_trait::async_trait]
            impl AgentBackend for SlowPromptOpenBackend {
                async fn prompt(
                    &self,
                    _s: &SessionId,
                    _parts: Vec<Part>,
                ) -> Result<BackendStream, BridgeError> {
                    panic!("warm prompt-open owner must use prompt_with_observers")
                }

                async fn prompt_with_observers(
                    &self,
                    _s: &SessionId,
                    _parts: Vec<Part>,
                    observers: BackendObservers,
                ) -> Result<BackendStream, BridgeError> {
                    observers
                        .rich
                        .expect("test supplies a rich sink")
                        .record(bridge_core::orch::OrchEventKind::Plan { entries: vec![] });
                    self.rich_recorded.notify_one();
                    std::future::pending().await
                }

                async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                    Ok(())
                }
            }

            Ok(NodeTurn {
                selection: None,
                backend: Arc::new(SlowPromptOpenBackend {
                    rich_recorded: self.rich_recorded.clone(),
                }),
                session: SessionId::parse("warm-slow-prompt-open").unwrap(),
                seed: None,
                cleanup: Box::new(NoopCleanup),
            })
        }
    }

    #[tokio::test]
    async fn dispatcher_cancel_during_prompt_open_emits_explicit_no_usage() {
        let rec = Arc::new(PromptOpenFinalizationRec::default());
        let token = CancellationToken::new();
        let cancel = token.clone();
        let rich_recorded = Arc::new(tokio::sync::Notify::new());
        let cancel_after_record = rich_recorded.clone();
        tokio::spawn(async move {
            cancel_after_record.notified().await;
            cancel.cancel();
        });
        let rich_sink = Arc::new(PromptOpenRichSink::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: Some(Arc::new(PromptOpenRichFactory {
                sink: rich_sink.clone(),
            })),
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(UsageRegistry));

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            exec.run_with_context_and_dispatcher(
                make_single_node_graph(),
                "inp".into(),
                "run-cancel-prompt-open".into(),
                token,
                ctx,
                Arc::new(SlowPromptOpenDispatcher { rich_recorded }),
            )
            .collect::<Vec<_>>(),
        )
        .await
        .expect("cancellation must preempt warm prompt setup");

        assert_eq!(
            rec.0.lock().unwrap().as_slice(),
            ["turn_finished", "no_usage_finalized", "node_finished"]
        );
        assert_eq!(rich_sink.events.load(Ordering::SeqCst), 1);
        assert_eq!(rich_sink.flushes.load(Ordering::SeqCst), 1);
    }

    struct FailingPromptOpenDispatcher;
    #[async_trait::async_trait]
    impl WorkflowNodeDispatcher for FailingPromptOpenDispatcher {
        async fn checkout(
            &self,
            _wf_id: &str,
            _node: &WorkflowNode,
            _run_id: &str,
            _ctx: &WorkflowRunContext,
        ) -> Result<NodeTurn, BridgeError> {
            struct FailingPromptOpenBackend;
            #[async_trait::async_trait]
            impl AgentBackend for FailingPromptOpenBackend {
                async fn prompt(
                    &self,
                    _s: &SessionId,
                    _parts: Vec<Part>,
                ) -> Result<BackendStream, BridgeError> {
                    Err(BridgeError::AgentTimedOut)
                }

                async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
                    Ok(())
                }
            }

            Ok(NodeTurn {
                selection: None,
                backend: Arc::new(FailingPromptOpenBackend),
                session: SessionId::parse("warm-failing-prompt-open").unwrap(),
                seed: None,
                cleanup: Box::new(NoopCleanup),
            })
        }
    }

    #[tokio::test]
    async fn dispatcher_prompt_error_emits_explicit_no_usage() {
        let rec = Arc::new(PromptOpenFinalizationRec::default());
        let ctx = WorkflowRunContext {
            post_recording_exit_fault: None,
            session_cwd: None,
            make_rich_sink: None,
            observer: rec.clone(),
            parent_traceparent: None,
            task_id: None,
            prompt_id: None,
            harvest_audit_store: Arc::new(NoopHarvestAuditStore),
            observer_key: None,
        };
        let exec = WorkflowExecutor::new(Arc::new(UsageRegistry));

        exec.run_with_context_and_dispatcher(
            make_single_node_graph(),
            "inp".into(),
            "run-error-prompt-open".into(),
            CancellationToken::new(),
            ctx,
            Arc::new(FailingPromptOpenDispatcher),
        )
        .collect::<Vec<_>>()
        .await;

        assert_eq!(
            rec.0.lock().unwrap().as_slice(),
            ["turn_finished", "no_usage_finalized", "node_finished"]
        );
    }

    fn prompt_barrier_fixture() -> (WorkflowExecutor, Arc<PromptRec>) {
        let rec = Arc::new(PromptRec::default());
        let registry = Arc::new(FakeRegistry {
            backends: [("codex".to_owned(), ("done".to_owned(), rec.clone()))].into(),
        });
        (WorkflowExecutor::new(registry), rec)
    }

    #[tokio::test]
    async fn prompt_dispatch_barrier_completes_before_provider_poll() {
        let (executor, rec) = prompt_barrier_fixture();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let barrier: PromptDispatchBarrier = {
            let entered = entered.clone();
            let release = release.clone();
            Arc::new(move || {
                let entered = entered.clone();
                let release = release.clone();
                Box::pin(async move {
                    entered.notify_one();
                    let permit = release.acquire().await.unwrap();
                    permit.forget();
                })
            })
        };
        let telemetry = Arc::new(
            bridge_core::attempt_activity::AttemptTelemetrySinkFactory::new(
                "workflow-barrier-evidence",
            ),
        );
        let ctx = WorkflowDiagnosticContext::in_memory(WorkflowRunContext {
            make_rich_sink: Some(telemetry.clone()),
            ..WorkflowRunContext::default()
        })
        .with_prompt_dispatch_barrier(barrier);
        let run = tokio::spawn(async move {
            executor
                .run_with_diagnostic_context(
                    make_single_node_graph(),
                    "input".into(),
                    "run".into(),
                    CancellationToken::new(),
                    ctx,
                )
                .collect::<Vec<_>>()
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
            .await
            .unwrap();
        assert!(
            rec.prompts.lock().unwrap().is_empty(),
            "provider prompt must remain unpolled while the durable barrier is pending"
        );
        assert_eq!(
            telemetry.evidence().turn_count(),
            0,
            "a canceled or blocked barrier must not register a provider turn"
        );
        release.add_permits(1);
        let events = run.await.unwrap();
        assert!(!rec.prompts.lock().unwrap().is_empty());
        assert_eq!(telemetry.evidence().turn_count(), 1);
        assert!(matches!(
            events.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Completed,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn cancellation_before_prompt_poll_does_not_claim_acceptance() {
        let (executor, rec) = prompt_barrier_fixture();
        let barrier_calls = Arc::new(AtomicUsize::new(0));
        let barrier: PromptDispatchBarrier = {
            let barrier_calls = barrier_calls.clone();
            Arc::new(move || {
                let barrier_calls = barrier_calls.clone();
                Box::pin(async move {
                    barrier_calls.fetch_add(1, Ordering::SeqCst);
                })
            })
        };
        let token = CancellationToken::new();
        token.cancel();
        let events = executor
            .run_with_diagnostic_context(
                make_single_node_graph(),
                "input".into(),
                "run".into(),
                token,
                WorkflowDiagnosticContext::in_memory(WorkflowRunContext::default())
                    .with_prompt_dispatch_barrier(barrier),
            )
            .collect::<Vec<_>>()
            .await;

        assert_eq!(barrier_calls.load(Ordering::SeqCst), 0);
        assert!(rec.prompts.lock().unwrap().is_empty());
        assert!(matches!(
            events.last().unwrap().as_ref().unwrap(),
            WorkflowEvent::Terminal {
                outcome: WorkflowOutcome::Canceled,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod accounting_settlement_regression {
    use super::*;
    use bridge_core::{accounting::AccountingV1, harvest::*, ids::*, task_store::*};

    // Admit a real single-use preparation, then fail only its settlement write.
    struct RejectSettlement;
    #[async_trait::async_trait]
    impl HarvestAuditStore for RejectSettlement {
        async fn commit_bundle(
            &self,
            _: HarvestRawRecordV1,
            _: HarvestSanitizationDecisionV1,
        ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
            unreachable!()
        }
        async fn get_by_audit_id(
            &self,
            _: &str,
        ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            unreachable!()
        }
        async fn get_by_attempt_key(
            &self,
            _: &str,
            _: &str,
            _: u32,
            _: &str,
        ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            unreachable!()
        }
        async fn list_by_task_id(
            &self,
            _: &str,
            _: Option<&str>,
            _: u32,
        ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
            unreachable!()
        }
    }
    #[async_trait::async_trait]
    impl TaskStore for RejectSettlement {
        async fn start_usage_attempt_v1(&self, _: &UsageAttemptV1) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn update_usage_attempt_v1(
            &self,
            _: &str,
            _: bool,
            _: Option<UsageSnapshot>,
            _: bool,
        ) -> Result<(), BridgeError> {
            Err(BridgeError::StoreFailure)
        }
        async fn create(&self, _: &TaskRecord) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn set_terminal(
            &self,
            _: &TaskId,
            _: TaskRecordStatus,
            _: Option<&str>,
            _: Option<&str>,
            _: i64,
        ) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn get(&self, _: &TaskId) -> Result<Option<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn list(&self, _: usize) -> Result<Vec<TaskRecord>, BridgeError> {
            unreachable!()
        }
        async fn sweep_interrupted(&self, _: i64) -> Result<u64, BridgeError> {
            unreachable!()
        }
        async fn cancel_if_working(&self, _: &TaskId, _: i64) -> Result<bool, BridgeError> {
            unreachable!()
        }
        async fn put_node_checkpoint(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &str,
            _: bool,
            _: i64,
        ) -> Result<(), BridgeError> {
            unreachable!()
        }
        async fn node_checkpoints(
            &self,
            _: &TaskId,
        ) -> Result<Vec<(NodeId, String, bool, Option<UsageSnapshot>)>, BridgeError> {
            unreachable!()
        }
        async fn claim_resume_attempt(
            &self,
            _: &TaskId,
            _: u32,
            _: i64,
        ) -> Result<ResumeClaim, BridgeError> {
            unreachable!()
        }
        async fn record_node_started(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &OperationId,
            _: i64,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn put_node_checkpoint_sequenced(
            &self,
            _: &TaskId,
            _: &NodeId,
            _: &OperationId,
            _: &str,
            _: bool,
            _: i64,
            _: Option<&UsageSnapshot>,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn set_terminal_sequenced(
            &self,
            _: &TaskId,
            _: &OperationId,
            _: TaskRecordStatus,
            _: Option<&str>,
            _: Option<&str>,
            _: i64,
        ) -> Result<i64, BridgeError> {
            unreachable!()
        }
        async fn journal_from(
            &self,
            _: &TaskId,
            _: i64,
        ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
            unreachable!()
        }
        async fn progress_snapshot(&self, _: &TaskId) -> Result<TaskProgressSnapshot, BridgeError> {
            unreachable!()
        }
        async fn working_tasks(&self) -> Result<Vec<TaskRecord>, BridgeError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn settlement_preserves_original_class_and_grants_no_replay() {
        let invocation = WorkflowAccountingInvocationV1::new(
            AccountingV1::new(Arc::new(RejectSettlement)),
            AttemptIdentity::initial().unwrap(),
            WorkflowId::parse("settlement").unwrap(),
        );
        let prepared = invocation
            .select(
                &NodeId::parse("node").unwrap(),
                &AgentId::parse("agent").unwrap(),
                "preflight",
                &Default::default(),
            )
            .unwrap()
            .prepare()
            .await
            .unwrap();
        let original = BridgeError::ConfigMismatch {
            field: "provider_selection",
        };
        let failure = settle_accounting_preparation(&mut Some(prepared), original.clone())
            .await
            .unwrap_err();
        assert_eq!(failure.original, original);
        assert_eq!(classify_failure(&failure.original), FailureClass::Config);
        assert_eq!(failure.persistence, Some(BridgeError::StoreFailure));
        assert_eq!(
            failure.replay,
            bridge_core::routing::ReplayEvidenceV1::default()
        );
        assert_eq!(failure.cleanup, BackendCleanupDispositionV1::Unknown);
        assert!(PreflightFailure::Accounting(failure).retain_in_run_cache());
    }
}

#[cfg(test)]
mod candidate_poll_regression {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct CountingProvider(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl AgentBackend for CountingProvider {
        async fn prompt(
            &self,
            _: &SessionId,
            _: Vec<Part>,
        ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(BridgeError::ModelNotAvailable)
        }
        async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancellation_during_scope_validation_never_polls_provider() {
        let polls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(std::sync::Barrier::new(2));
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let release = gate.clone();
        let thread = std::thread::spawn(move || {
            release.wait();
            stop.cancel();
            release.wait();
        });
        let observed = Arc::new(AtomicBool::new(false));
        let backend = CandidatePollV1 {
            backend: Arc::new(CountingProvider(polls.clone())),
            observed: observed.clone(),
            cancel,
            first_poll: Arc::new(tokio::sync::Mutex::new(())),
            scope: Arc::new(move || {
                gate.wait();
                gate.wait();
                true
            }),
        };
        let result = backend
            .prompt_with_observers(
                &SessionId::parse("scope-cancel").unwrap(),
                vec![],
                BackendObservers::diagnostic_only(Arc::new(
                    bridge_core::diagnostics::NoopDiagnosticObserver::default(),
                )),
            )
            .await;
        thread.join().unwrap();
        assert_eq!(
            polls.load(Ordering::SeqCst),
            0,
            "canceled scope validation dispatched a provider poll"
        );
        assert!(!observed.load(Ordering::SeqCst));
        assert!(matches!(result, Err(BridgeError::SessionExpired)));
    }
}
