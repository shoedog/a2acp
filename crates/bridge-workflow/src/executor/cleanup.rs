use super::*;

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
pub(super) type NodeFut<'a> =
    std::pin::Pin<Box<dyn futures::Future<Output = TimedNodeCompletionV1> + Send + 'a>>;
pub(super) type TimedNodeCompletionV1 = (NodeId, u64, Result<NodeRunOutput, AccountingFailureV1>);
pub(super) type ReadyEventEvidenceValueV1 =
    (String, Option<String>, Option<PolicyTriggerBarrierResultV1>);
pub(super) type ReadyEventEvidenceV1 = BTreeMap<NodeId, ReadyEventEvidenceValueV1>;

pub(super) enum SchedulerWakeV1<T> {
    NodeCompletion(Option<T>),
    BarrierAcknowledgement(PolicyTriggerBarrierResultV1),
    Control(sa::SchedulerArmV1),
}

impl<T> SchedulerWakeV1<T> {
    pub(super) fn arm(&self) -> sa::SchedulerArmV1 {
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

pub(super) struct ArbitratedReadyBatchV1<T> {
    pub(super) winner: sa::SchedulerArmV1,
    pub(super) ready: Vec<(NodeId, u64, T)>,
    pub(super) nodes_to_cancel: Vec<NodeId>,
    pub(super) post_cutoff_nodes: HashSet<NodeId>,
    pub(super) cutoff_applied: bool,
}

pub(super) fn arbitrate_ready_batch_v1<T>(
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

pub(super) async fn wait_for_attempt_offset_v1(
    schedule: &AttemptScheduleV1,
    started_ms: u64,
    bound_ms: u64,
) {
    loop {
        let remaining_ms = schedule.observe(started_ms, bound_ms).remaining_ms;
        if remaining_ms == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(remaining_ms)).await;
    }
}

pub(super) fn scheduler_cleanup_record_v1(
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

pub(super) fn scheduler_impossibility_proof_v1(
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
pub(super) struct NodeHarvestMeta {
    pub(super) context: TurnContext,
    pub(super) mode: HarvestSanitizationMode,
    pub(super) capability: PrefixAttestationCapability,
    pub(super) producer_id: String,
    pub(super) status: PrefixAttestationStatus,
    pub(super) origin: CompletionBodyOrigin,
}

pub(super) struct NodeRunOutput {
    pub(super) text: String,
    pub(super) ok: bool,
    pub(super) usage: Option<UsageSnapshot>,
    pub(super) disposition: NodeDisposition,
    pub(super) primary_error: Option<BridgeError>,
    pub(super) harvest: NodeHarvestMeta,
    pub(super) candidate_completion: Option<CandidateCompletionV1>,
}

// Successful candidates project the shared node decision after harvest and policy
// selection (NodeCompletion). The CLI separately arbitrates the run result.
// The existing transaction publishes progress, checkpoint and journal together.
pub(super) struct CandidateCompletionV1 {
    pub(super) store: Arc<dyn TaskStore>,
    pub(super) task: bridge_core::ids::TaskId,
    pub(super) node: NodeId,
    pub(super) expected: CandidateProgressV1,
}
impl CandidateCompletionV1 {
    pub(super) async fn publish(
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
pub(super) fn node_harvest_meta_from_context(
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
pub(super) fn node_harvest_meta(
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
pub(super) fn node_run_output(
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
pub(super) enum NodeDisposition {
    Completed,
    CompletedDegraded,
    Failed,
    Canceled,
    SkippedDependency,
    NotStartedPolicy,
}

impl NodeDisposition {
    pub(super) fn from_turn(outcome: &TurnOutcome) -> Self {
        match outcome {
            TurnOutcome::Success => Self::Completed,
            TurnOutcome::Failed(_) => Self::Failed,
            TurnOutcome::Canceled => Self::Canceled,
        }
    }

    pub(super) fn workflow_outcome(self) -> WorkflowOutcome {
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

pub(super) struct WorkflowCleanupTracker {
    pub(super) clock: Arc<dyn bridge_core::attempt_activity::MonotonicClock>,
    pub(super) state: std::sync::Mutex<WorkflowCleanupState>,
}

impl Default for WorkflowCleanupTracker {
    fn default() -> Self {
        Self::new(Arc::new(
            bridge_core::attempt_activity::SystemMonotonicClock::start(),
        ))
    }
}

#[derive(Default)]
pub(super) struct WorkflowCleanupState {
    pub(super) observed: u32,
    pub(super) failed: bool,
    pub(super) disposition: BackendCleanupDispositionV1,
    pub(super) intervals: Vec<(u64, u64)>,
    pub(super) nodes: BTreeMap<NodeId, NodeCleanupState>,
}

#[derive(Default)]
pub(super) struct NodeCleanupState {
    pub(super) observed: u32,
    pub(super) failed: bool,
    pub(super) disposition: BackendCleanupDispositionV1,
    pub(super) intervals: Vec<(u64, u64)>,
    pub(super) failure: Option<BridgeError>,
    pub(super) last_result: Option<Result<BackendCleanupDispositionV1, BridgeError>>,
    /// The sessions this node configured, and the backend that owns each one's checkout
    /// (slice 2c2, P3).
    ///
    /// A `Vec` rather than an `Option`, because a node's attempts can be served by DIFFERENT
    /// backend instances: a transient failure invalidates the registry entry and the retry
    /// resolves a fresh one, whose checkout map knows nothing about the previous instance's
    /// retained entry. Settling only the last one would strand every earlier attempt's checkout.
    pub(super) checkouts: Vec<WorkflowCheckoutOwnerV1>,
}

/// One materialized checkout of the workflow, and the backend entitled to dispose of it.
///
/// **The executor deliberately does not know whether a checkout exists.** It records every session
/// it successfully configured and lets the worktree layer answer `NoCheckoutUnderCustody` for the
/// ones it does not own — which is every V2 session and every non-worktree backend. That is the
/// fail-closed direction: a session the executor forgot to record is a checkout nobody settles,
/// whereas a session it records needlessly costs one map lookup.
#[derive(Clone)]
pub(super) struct WorkflowCheckoutOwnerV1 {
    pub(super) session: SessionId,
    pub(super) backend: Arc<dyn AgentBackend>,
}

impl WorkflowCheckoutOwnerV1 {
    /// Same session AND same backend instance. Both halves matter: the same session id served by
    /// two backend instances is two map entries to settle, and one backend serving two sessions is
    /// two checkouts.
    pub(super) fn is_same_owner(&self, other: &Self) -> bool {
        self.session == other.session && Arc::ptr_eq(&self.backend, &other.backend)
    }
}

impl WorkflowCleanupTracker {
    pub(super) fn new(clock: Arc<dyn bridge_core::attempt_activity::MonotonicClock>) -> Self {
        Self {
            clock,
            state: std::sync::Mutex::new(WorkflowCleanupState::default()),
        }
    }

    pub(super) fn elapsed_ms(&self) -> u64 {
        self.clock.elapsed_ms()
    }

    pub(super) fn record(
        &self,
        node: &NodeId,
        started_ms: u64,
        result: &Result<BackendCleanupDispositionV1, BridgeError>,
    ) {
        self.record_interval(node, started_ms, self.elapsed_ms(), result);
    }

    pub(super) fn record_interval(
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
    pub(super) fn record_checkout(
        &self,
        node: &NodeId,
        session: &SessionId,
        backend: &Arc<dyn AgentBackend>,
    ) {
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
    pub(super) fn materialized_checkouts(&self) -> Vec<(NodeId, WorkflowCheckoutOwnerV1)> {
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

    pub(super) fn node_observation(&self, node: &NodeId) -> (NodeCleanupV1, Option<BridgeError>) {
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

    pub(super) fn observation(&self) -> (WorkflowCleanupDisposition, u64) {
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
pub(super) fn workflow_checkout_outcome(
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
pub(super) fn terminal_error_checkout_outcome(cancelled: bool) -> WorkflowCheckoutOutcomeV1 {
    WorkflowCheckoutOutcomeV1::NotHealthy(if cancelled {
        CheckoutPreservationReasonV1::Cancellation
    } else {
        CheckoutPreservationReasonV1::NodeFailure
    })
}

/// Settle every owner recorded by the workflow cleanup tracker exactly once for this executor
/// path. The tracker deduplicates an exact `(node, session, backend)` re-record and is never
/// cleared, so this covers checkouts whose node-level cleanup already ran too.
pub(super) async fn settle_materialized_workflow_checkouts(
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
                target: "bridge_workflow::executor",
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
pub(super) const POST_DEADLINE_CUSTODY_BOUND_MS: u64 = 5_000;

/// Settle every owner recorded by the workflow cleanup tracker concurrently,
/// bounded on `schedule` so a single contended custody lock cannot block other
/// siblings or hang error emission after a cleanup deadline.
pub(super) async fn settle_materialized_workflow_checkouts_bounded(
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
                target: "bridge_workflow::executor",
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
                target: "bridge_workflow::executor",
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
pub(super) async fn transfer_cleanup_deadline_for_nodes(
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
                target: "bridge_workflow::executor",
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
                    target: "bridge_workflow::executor",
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

pub(super) fn interval_union_ms(mut intervals: Vec<(u64, u64)>) -> u64 {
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

pub(super) async fn cleanup_warm_turn(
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

pub(super) const WORKFLOW_PREFLIGHT_PROMPT: &str = "Reply with exactly PONG and nothing else.";
pub(super) const PREFLIGHT_OBSERVER_ATTEMPT_BASE: u32 = 10_000;

pub(super) fn is_exact_preflight_pong(text: &str) -> bool {
    text == "PONG"
}

pub(super) type PreflightCacheEntry =
    Arc<tokio::sync::OnceCell<Result<PreflightDecision, PreflightFailure>>>;
pub(super) type PreflightCache = Arc<tokio::sync::Mutex<HashMap<String, PreflightCacheEntry>>>;

#[derive(Clone)]
pub(super) enum PreflightSource<'a> {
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
    pub(super) fn agent(&self) -> &bridge_core::ids::AgentId {
        match self {
            Self::Legacy { entry, .. } => &entry.id,
            Self::Bound { identity, .. } => &identity.selection.agent,
        }
    }

    pub(super) fn preflight(&self) -> bool {
        match self {
            Self::Legacy { entry, .. } => entry.preflight,
            Self::Bound { identity, .. } => identity.selection.preflight,
        }
    }

    pub(super) fn frozen_controls(&self) -> Option<&ep::FrozenWorkflowControlsV1> {
        match self {
            Self::Legacy { .. } => None,
            Self::Bound { authority, .. } => Some(&authority.run_spec.controls),
        }
    }

    pub(super) fn primary_model(&self) -> Option<String> {
        match self {
            Self::Legacy { entry, .. } => entry.model.clone(),
            Self::Bound { identity, .. } => identity.selection.effective_model.clone(),
        }
    }

    pub(super) fn candidates(&self) -> Vec<Option<String>> {
        match self {
            Self::Legacy { entry, .. } => WorkflowExecutor::preflight_candidates(entry),
            Self::Bound { identity, .. } => identity.selection.candidates(),
        }
    }

    pub(super) fn cache_key(&self) -> String {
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
pub(super) struct PreflightDecision {
    pub(super) selected_model: Option<String>,
    pub(super) substituted_from: Option<String>,
    pub(super) candidate_ordinal: u16,
}

#[derive(Clone, Debug)]
pub(super) enum PreflightFailure {
    Canceled,
    Accounting(AccountingFailureV1),
    Hard {
        message: String,
        failure_class: FailureClass,
        retain_in_run_cache: bool,
    },
}

impl PreflightFailure {
    pub(super) fn retain_in_run_cache(&self) -> bool {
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
pub(super) struct AttemptSummary {
    pub(super) attempt: u32,
    pub(super) model: Option<String>,
    pub(super) duration: std::time::Duration,
    pub(super) usage: Option<UsageSnapshot>,
    pub(super) reason: String,
}

pub(super) fn model_label(model: Option<&str>) -> String {
    model.unwrap_or("<default>").to_string()
}

pub(super) fn usage_label(usage: Option<&UsageSnapshot>) -> String {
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

pub(super) fn format_attempt_summaries(attempts: &[AttemptSummary]) -> String {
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

pub(super) fn stream_dropped_error() -> BridgeError {
    BridgeError::agent_crashed("backend stream ended before terminal Done")
}

pub(super) async fn record_synthetic_failure(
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
pub(super) enum ColdCleanupAction {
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
pub(super) enum ColdExitV1 {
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
    pub(super) fn preservation_reason(self) -> Option<CheckoutPreservationReasonV1> {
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
pub(super) async fn preserve_checkout_before_signal(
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
                target: "bridge_workflow::executor",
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
pub(super) async fn preserve_then_cleanup_cold_session(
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

pub(super) async fn cleanup_cold_session(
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

pub(super) async fn cancel_and_forget_preflight_session(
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

pub(super) enum RenderInput {
    Freeform(String),
    Spec(bridge_core::task_spec::TaskSpec),
    Invalid(String),
}

pub(super) fn parse_for_render(raw: &str) -> RenderInput {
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

pub(super) fn render_vars_for_input(input: &str) -> Result<Vec<(String, String)>, String> {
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
