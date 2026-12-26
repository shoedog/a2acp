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
#[path = "executor_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "executor_observability_tests.rs"]
mod observability_tests;

#[cfg(test)]
#[path = "executor_accounting_settlement_tests.rs"]
mod accounting_settlement_regression;

#[cfg(test)]
#[path = "executor_candidate_poll_tests.rs"]
mod candidate_poll_regression;
