use super::*;

/// Typed marker that `run_local_chain` requires: it is minted only when no dispatcher is present. It
/// does not itself enforce exclusion. The dispatcher refusal in `run_node` (`BindUnsupported` when a
/// dispatcher meets frozen authority) is what keeps a retained provider conversation from ever
/// reaching a different agent; this marker makes that precondition explicit at the activation
/// boundary. It has one constructor, and an envelope context identifier is not an input to it.
/// `run_candidate_tracked` does not take the marker: it builds its own executor with no dispatcher
/// and drives `run_cold_node` directly, so it is a cold-only seam that cannot address a retained
/// conversation.
#[derive(Clone, Copy)]
pub(super) struct ColdOwnershipV1(pub(super) ());

impl ColdOwnershipV1 {
    pub(super) fn affirm(dispatcher: Option<&Arc<dyn WorkflowNodeDispatcher>>) -> Option<Self> {
        dispatcher.is_none().then_some(Self(()))
    }
}

pub(super) struct LocalWorkflowFallbackV1 {
    pub(super) admission: Arc<crate::admission::WorkflowAdmissionV1>,
    pub(super) admitted: crate::admission::AdmittedWorkflowRunV1,
    pub(super) store: Arc<dyn TaskStore>,
    pub(super) task: bridge_core::ids::TaskId,
    pub(super) entries: Vec<Arc<AgentEntry>>,
    pub(super) restored: Option<RestoredWorkflowFallbackV1>,
}

pub(super) struct RestoredWorkflowFallbackV1 {
    pub(super) pending: std::sync::Mutex<HashMap<NodeId, WorkflowCandidateRunV1>>,
    pub(super) completed: HashMap<NodeId, CandidateOutputV1>,
}

/// Durable execution boundary for explicitly admitted, cold candidates.
#[doc(hidden)]
pub struct WorkflowCandidateRunV1 {
    pub(super) store: Arc<dyn TaskStore>,
    pub(super) task: bridge_core::ids::TaskId,
    pub(super) node: NodeId,
    pub progress: CandidateProgressV1,
    pub before_poll: Option<PromptDispatchBarrier>,
    pub(super) routing: Option<FrozenFallbackInvocationV1>,
    pub(super) position: usize,
    pub(super) preceding: Option<AccountingFailureV1>,
    pub(super) retry: bool,
    pub(super) restored: bool,
    // Set only by a resolution/configuration failure followed by successful
    // preparation settlement. Never inferred from an idle prompt observer.
    pub(super) substitutable_preparation: Option<BridgeError>,
    pub(super) cleanup_refused: bool,
    pub(super) preparation_substituted: bool,
    pub(super) authority_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub(super) observer_key: Option<String>,
    pub(super) harvest: Option<NodeHarvestMeta>,
    pub(super) failure: Option<AccountingFailureV1>,
    pub(super) effects: Arc<bridge_core::attempt_activity::ReplayEffectRecorderV1>,
    pub(super) observers: Option<BackendObservers>,
    pub(super) parts: Option<Vec<Part>>,
    pub(super) poll_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub(super) observed: Arc<std::sync::atomic::AtomicBool>,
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
    pub(super) async fn restore(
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

    pub(super) fn may_retain_preceding(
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

    pub(super) fn restored_accounting_failure(&self, failure: &AccountingFailureV1) -> bool {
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
    pub(super) fn stop_with_failure(
        &mut self,
        mut failure: AccountingFailureV1,
    ) -> AccountingFailureV1 {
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

    pub(super) async fn publish(&mut self, next: CandidateProgressV1) -> Result<(), BridgeError> {
        self.store
            .put_candidate_progress_v1(&self.task, &self.node, Some(&self.progress), &next)
            .await?;
        self.progress = next;
        Ok(())
    }
}

pub(super) struct CandidateDiagnosticFactory(pub(super) Arc<dyn DiagnosticObserver>);
impl DiagnosticObserverFactory for CandidateDiagnosticFactory {
    fn make(&self, _: &NodeId, _: u32) -> Arc<dyn DiagnosticObserver> {
        self.0.clone()
    }
}

// Routing observes the same activity that the ordinary persisted telemetry receives.
pub(super) struct CandidateActivityV1 {
    pub(super) ordinary: Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
    pub(super) effects: Arc<bridge_core::attempt_activity::ReplayEffectRecorderV1>,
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
pub(super) struct CandidatePollV1 {
    pub(super) backend: Arc<dyn AgentBackend>,
    pub(super) observed: Arc<std::sync::atomic::AtomicBool>,
    pub(super) cancel: CancellationToken,
    pub(super) scope: Arc<dyn Fn() -> bool + Send + Sync>,
    pub(super) first_poll: Arc<tokio::sync::Mutex<()>>,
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

pub(super) struct FrozenBoundEntryUse {
    pub(super) bound: BoundEntryUseV1,
    pub(super) provider_effect: Arc<BoundProviderEffectV1>,
    pub(super) config: EffectiveConfig,
}

// Compare the declaration with the exact entry and effective cwd already bound
// to this admission, before accounting, resolution or configuration can escape.
pub(super) fn candidate_matches_admission(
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

pub(super) struct FrozenAttemptUse {
    pub(super) frozen: FrozenBoundEntryUse,
    pub(super) backend: Arc<dyn AgentBackend>,
}

pub(super) enum WorkflowAttemptUse {
    Legacy {
        resolved: Resolved,
        config: EffectiveConfig,
        bound: Option<Arc<BoundEntryUseV1>>,
    },
    Bound(FrozenAttemptUse),
}

impl WorkflowAttemptUse {
    pub(super) fn selection(&self) -> (&AgentId, &EffectiveConfig) {
        let agent = match self {
            Self::Legacy { resolved, .. } => &resolved.entry.id,
            Self::Bound(bound) => &bound.frozen.bound.entry.id,
        };
        (agent, self.config())
    }

    pub(super) fn backend(&self) -> &Arc<dyn AgentBackend> {
        match self {
            Self::Legacy { resolved, .. } => &resolved.backend,
            Self::Bound(bound) => &bound.backend,
        }
    }

    pub(super) fn config(&self) -> &EffectiveConfig {
        match self {
            Self::Legacy { config, .. } => config,
            Self::Bound(bound) => &bound.frozen.config,
        }
    }

    pub(super) async fn configure_session(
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

    pub(super) fn into_retry_invalidation(
        self,
        agent: &bridge_core::ids::AgentId,
    ) -> RetryInvalidation {
        match self {
            Self::Legacy {
                bound: Some(bound), ..
            } => RetryInvalidation::LegacyBound(bound),
            Self::Legacy { bound: None, .. } => RetryInvalidation::Legacy(agent.clone()),
            Self::Bound(bound) => bound.frozen.into_retry_invalidation(),
        }
    }
}

pub(super) enum RetryInvalidation {
    Legacy(bridge_core::ids::AgentId),
    LegacyBound(Arc<BoundEntryUseV1>),
    Bound {
        bound: BoundEntryUseV1,
        effect_digest: Sha256HexV1,
    },
}

impl FrozenBoundEntryUse {
    pub(super) fn into_retry_invalidation(self) -> RetryInvalidation {
        RetryInvalidation::Bound {
            effect_digest: self.provider_effect.frozen().effect.effect_digest.clone(),
            bound: self.bound,
        }
    }
}

impl RetryInvalidation {
    pub(super) async fn apply(self, registry: &dyn AgentRegistry) {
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
pub(super) fn workflow_turn_liveness_v1(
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
pub(super) fn observed_workflow_turn_liveness_v1(
    controls: Option<&ep::FrozenWorkflowControlsV1>,
    ctx: &WorkflowRunContext,
) -> TurnLivenessRequestV1 {
    TurnLivenessRequestV1 {
        observer_key: ctx.observer_key.clone(),
        ..workflow_turn_liveness_v1(controls)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn node_turn_context(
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

pub(super) fn start_node_observation(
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
pub(super) async fn settle_accounting_preparation(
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
pub(super) struct WorkflowEofObserver {
    pub(super) backend: Arc<dyn AgentBackend>,
    pub(super) eof: Arc<std::sync::atomic::AtomicBool>,
}
impl WorkflowEofObserver {
    // Capture-generated MissingTerminal represents raw EOF; native errors stay intact.
    pub(super) fn without_capture_eof(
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

    pub(super) fn observe(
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

pub(super) fn accounting_selection_matches(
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

pub(super) async fn prompt_accounted_turn(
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
pub(super) async fn prompt_prepared_workflow_turn<E, F, Fut>(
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
