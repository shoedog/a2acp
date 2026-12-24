use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use bridge_core::attestation::{
    append_attestation_contract_to_last_part, prefix_attestation_request_for_capability,
    HarvestSanitizationMode, PrefixAttestationCapability,
};
use bridge_core::domain::{AgentOverride, Effort, InjectRequest, Part, PermitDecision};
use bridge_core::error::BridgeError;
#[cfg(test)]
use bridge_core::ids::OperationId;
use bridge_core::ids::{AgentId, BatchId, ContextId, SessionId, TaskId, WorkflowId};
use bridge_core::orch::{AgentSessionCaps, TerminalUsage, UsageSnapshot};
use bridge_core::permission::{PermKey, PermissionRegistry, PermissionResolution, TurnMeta};
use bridge_core::ports::{
    classify_failure, AgentBackend, AgentRegistry, BackendObservers, BackendStream,
    DiagnosticObserver, FailureClass, ObsEvent, Observer, PolicyEngine, SessionStore, TurnContext,
    TurnOutcome, UsageFinalization,
};
use bridge_core::session_cwd::SessionCwd;
use bridge_core::task_store::{BatchSummary, TaskRecord, TaskRecordStatus, TaskStore};
use bridge_core::terminal_evidence::*;
use bridge_core::translator::{AccountingFailureV1, Event, EventKind, TaskOutcome, Translator};
use bridge_workflow::executor::{WorkflowExecutor, WorkflowRunContext};
use bridge_workflow::graph::WorkflowGraph;
use futures::{FutureExt, StreamExt};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::batch::{BatchDeps, BatchParams, BatchRuntime};
use crate::clock::Clock;
use crate::detached::{
    reconcile_pending_terminal_projections, reconcile_terminal_checkpoints,
    resume_non_batch_tasks_with_accounting, spawn_detached_workflow_accounted,
    workflow_prompt_dispatch_barrier_with_state, workflow_terminal_summary_barrier,
    AttemptTelemetryState, DetachedDeps, TaskProgressHub,
};
use crate::dispatch::{TaskBinding, WarmCompletionExit, WarmCompletionGuard};
use crate::params::{OpParams, PermitParams};
use crate::turn_parts::assemble_turn_parts;

static PROMPT_ID_SEQ: AtomicU64 = AtomicU64::new(1);
const DIRECT_DIAGNOSTIC_CAPACITY: usize = 64;

fn direct_diagnostic_observer() -> Arc<dyn DiagnosticObserver> {
    Arc::new(
        bridge_core::diagnostics::InMemoryDiagnosticObserver::new(DIRECT_DIAGNOSTIC_CAPACITY)
            .expect("direct diagnostic capacity is nonzero"),
    )
}

// Provider telemetry can precede a prompt-open error. Such effects override
// the rejection's acceptance assertion, even when no translated stream opened.
struct ReplayActivity {
    inner: Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
    effects: Arc<AtomicBool>,
}
impl bridge_core::attempt_activity::AttemptRecorder for ReplayActivity {
    fn record(
        &self,
        phase: bridge_core::attempt_activity::AttemptPhase,
        reason: bridge_core::attempt_activity::ActivityReason,
        advance: u64,
    ) -> Option<bridge_core::attempt_activity::AttemptActivity> {
        use bridge_core::attempt_activity::ActivityReason::*;
        if matches!(reason, MessageDelta | ThoughtDelta | ToolTransition) {
            self.effects.store(true, Ordering::Relaxed);
        }
        self.inner.record(phase, reason, advance)
    }
    fn mark_overflowed(&self) {
        self.effects.store(true, Ordering::Release);
        self.inner.mark_overflowed();
    }
    fn tally(&self) -> Option<bridge_core::attempt_activity::ActivityTally> {
        self.inner.tally()
    }
}

// Cancellation can drop the caller while the session owner is still applying
// a model. Only the provider-poll boundary can disprove non-dispatch.
struct PendingSwitch {
    store: Arc<dyn bridge_core::task_store::TaskStore>,
    id: bridge_core::ids::AttemptId,
    observed: Arc<AtomicBool>,
    armed: bool,
}
impl Drop for PendingSwitch {
    fn drop(&mut self) {
        if !self.armed || self.observed.load(Ordering::Acquire) {
            return;
        }
        let store = self.store.clone();
        let id = self.id.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if store
                    .update_usage_attempt_v1(id.as_str(), false, None, true)
                    .await
                    .is_err()
                {
                    tracing::warn!("could not settle canceled model switch preparation");
                }
            });
        }
    }
}

// A rejected direct prompt may advance within its original operation only.
// This owner never resolves another adapter or checks out a second context.
type RetainedRecorder = Arc<
    dyn Fn(bridge_core::terminal_evidence::TurnEvidenceBinding) -> Arc<dyn TerminalEvidenceSink>
        + Send
        + Sync,
>;
struct RetainedChain {
    record: RetainedRecorder,
    run: std::sync::Mutex<Option<bridge_core::fallback_runtime::FrozenFallbackInvocationV1>>,
    manager: Arc<crate::session_manager::SessionManager>,
    registry: Arc<dyn AgentRegistry>,
    entry: Arc<bridge_core::domain::AgentEntry>,
    billing: Option<bridge_core::accounting::BillingSnapshotV1>,
    accounting: bridge_core::accounting::AccountingV1,
    history: Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
    owner: bridge_core::ids::AttemptIdentity,
    meta: TurnMeta,
    fingerprint: bridge_core::session_fingerprint::SessionSpecFingerprint,
    backend: Arc<dyn AgentBackend>,
    abort: CancellationToken,
}

#[async_trait::async_trait]
impl bridge_core::translator::RetainedPrompt for RetainedChain {
    async fn open(
        &self,
        backend: &bridge_core::accounting_backend::AccountingBackendV1,
        session: &SessionId,
        parts: Vec<Part>,
        usage: bridge_core::translator::PreparedAccountingTurnV1,
        observers: &mut BackendObservers,
        context: &mut TurnContext,
    ) -> Result<BackendStream, AccountingFailureV1> {
        use bridge_core::routing::ExclusionEvidenceV1::Excluded;
        use bridge_core::translator::AccountingSelectionV1;
        let mut run = self
            .run
            .lock()
            .unwrap()
            .take()
            .ok_or(BridgeError::InvalidStateTransition)?;
        let mut fp = self.fingerprint.clone();
        let mut attr = usage.attribution().clone();
        let effects = Arc::new(AtomicBool::new(false));
        observers.activity = Arc::new(ReplayActivity {
            inner: observers.activity.clone(),
            effects: effects.clone(),
        });
        let mut result = backend
            .prompt_prepared_v1(
                session,
                parts.clone(),
                usage.into_attempt(),
                Some(observers.clone()),
            )
            .await;
        loop {
            let mut failure = match result {
                Ok(stream) => return Ok(stream),
                Err(f) => f,
            };
            let Some(model) = fp.config.model.as_deref() else {
                return Err(failure);
            };
            let current = || {
                self.registry
                    .entry_snapshot(&fp.agent)
                    .is_some_and(|e| Arc::ptr_eq(&e, &self.entry))
            };
            if failure.persistence.is_some()
                || failure.replay.prompt_acceptance != Excluded
                || failure.replay.effects != Excluded
                || self.abort.is_cancelled()
                || !current()
                || effects.load(Ordering::Acquire)
                || !matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(60),
                        self.backend.rejected_turn_drained(session, model)
                    )
                    .await,
                    Ok(true)
                )
                || observers.terminal_evidence.deliverable_final_present()
                || effects.load(Ordering::Acquire)
            {
                return Err(failure);
            }
            failure = failure.with_checked_cleanup(Ok(
                bridge_core::ports::BackendCleanupDispositionV1::Complete,
            ));
            let (next, candidate) =
                run.transition(failure.clone(), self.abort.is_cancelled(), |next| {
                    if next.agent != fp.agent || next.model == model || !current() {
                        return Err(BridgeError::ConfigMismatch {
                            field: "fallback authority",
                        });
                    }
                    Ok(next.clone())
                })?;
            run = next;
            let scope = run.scope_guard();
            if !scope() || !self.manager.live_poll_allowed(&self.meta, session, &fp) {
                return Err(failure);
            }
            attr.effective_model = Some(candidate.model.clone());
            let selection = AccountingSelectionV1::new(self.owner.clone(), attr.clone())?;
            let id = selection.concrete.clone();
            let prepared = match selection
                .start_with_billing(&self.accounting, self.billing.as_ref())
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    failure.persistence = Some(e);
                    return Err(failure);
                }
            };
            let observed = Arc::new(AtomicBool::new(false));
            let mut pending = PendingSwitch {
                store: self.accounting.store.clone(),
                id,
                observed: observed.clone(),
                armed: true,
            };
            if self.abort.is_cancelled()
                || !scope()
                || !current()
                || effects.load(Ordering::Acquire)
                || self
                    .manager
                    .switch_live(&self.meta, session, &fp, &candidate.model)
                    .await
                    .is_err()
            {
                let settled = failure.settle(Some(prepared)).await;
                pending.armed = false;
                return Err(settled);
            }
            fp.config.model = Some(candidate.model);
            context.model = fp.config.model.clone();
            if let Err(error) = self
                .history
                .mark_prompt_acceptance(&self.owner.attempt_id, "dispatch_uncertain")
                .await
            {
                failure.persistence = Some(BridgeError::DurableEvidenceUnavailable {
                    reason: error.reason.as_str(),
                });
                let settled = failure.settle(Some(prepared)).await;
                pending.armed = false;
                return Err(settled);
            }
            self.backend
                .configure_turn(session, self.meta.clone())
                .await;

            let guard = {
                let (sm, meta, id, pin, abort, registry, entry, effects) = (
                    self.manager.clone(),
                    self.meta.clone(),
                    session.clone(),
                    fp.clone(),
                    self.abort.clone(),
                    self.registry.clone(),
                    self.entry.clone(),
                    effects.clone(),
                );
                move || {
                    if abort.is_cancelled()
                        || effects.load(Ordering::Acquire)
                        || !scope()
                        || !registry
                            .entry_snapshot(&pin.agent)
                            .is_some_and(|e| Arc::ptr_eq(&e, &entry))
                        || !sm.live_poll_allowed(&meta, &id, &pin)
                    {
                        return Err(BridgeError::SessionExpired);
                    }
                    Ok(None)
                }
            };
            let nonce = match bridge_core::attestation::generate_nonce() {
                Ok(nonce) => nonce,
                Err(error) => {
                    failure.persistence = Some(error);
                    let settled = failure.settle(Some(prepared)).await;
                    pending.armed = false;
                    return Err(settled);
                }
            };
            let binding = bridge_core::terminal_evidence::TurnEvidenceBinding {
                generation: self.meta.generation.saturating_add(1),
                session_id: session.as_str().to_owned(),
                turn_id: self.meta.turn_id.as_str().to_owned(),
                attempt_id: self.owner.attempt_id.as_str().to_owned(),
                marker_nonce: bridge_core::attestation::nonce_hex(&nonce),
            };
            let record = self.record.clone();
            let activity = observers.activity.clone();
            let poll = Arc::new(ProviderPollBackend {
                guard: std::sync::Mutex::new(Some(Arc::new(guard))),
                inner: self.backend.clone(),
                observed: observed.clone(),
                pending: std::sync::Mutex::new(Some(Box::new(move || (activity, record(binding))))),
                served_binding: None,
                leg: Default::default(),
                evidence: observers.terminal_evidence.clone(),
                effects: effects.clone(),
            });
            result = bridge_core::accounting_backend::AccountingBackendV1::new(poll.clone())
                .prompt_prepared_v1(
                    session,
                    parts.clone(),
                    prepared.with_provider_poll(observed.clone()).into_attempt(),
                    Some(observers.clone()),
                )
                .await;
            pending.armed = false;
            if let Some((_, sink)) = poll.leg.get() {
                observers.terminal_evidence = sink.clone();
            }
            if !observed.load(Ordering::Acquire) {
                if let Err(setup) = result {
                    failure.persistence = setup.persistence.or_else(|| {
                        (!matches!(setup.original, BridgeError::SessionExpired))
                            .then_some(setup.original)
                    });
                }
                return Err(failure);
            }
        }
    }
}

impl Coordinator {
    pub fn retained_chain_enabled(&self) -> bool {
        !self.mcp_fallback.is_empty()
            && !self.has_budget_policy()
            && self.registry.supports_admitted_resolution()
            && self.accounting.is_some()
            && self.workflow_history.is_some()
    }

    pub async fn retained_prompt(
        &self,
        meta: Option<&TurnMeta>,
        attempt: Option<&DirectAttemptHandle>,
        backend: &Arc<dyn AgentBackend>,
        abort: &CancellationToken,
    ) -> Option<Arc<dyn bridge_core::translator::RetainedPrompt>> {
        if !self.retained_chain_enabled() {
            return None;
        }
        let meta = meta?;
        let fp = self.session_manager.retained_fingerprint(meta).await?;
        let config = &fp.config;
        let source = self
            .mcp_fallback
            .iter()
            .find(|chain| {
                chain.source.agent == fp.agent
                    && Some(&chain.source.model) == config.model.as_ref()
                    && chain.steps.first().is_some_and(|s| s.agent == fp.agent)
            })?
            .source
            .clone();
        let overrides = AgentOverride {
            model: config.model.clone(),
            effort: config.effort,
            mode: config.mode.clone(),
        };
        let cwd = fp.cwd.as_deref().map(SessionCwd::parse).transpose().ok()?;
        let (entry, billing) =
            self.admit_served_candidate_with_billing(&source, &overrides, cwd.as_ref())?;
        let run = bridge_core::fallback_runtime::FrozenFallbackInvocationV1::freeze(
            self.mcp_fallback.clone(),
            source,
        )?;
        Some(Arc::new(RetainedChain {
            record: Arc::new(attempt?.barrier.retained_leg_recorder()),
            run: std::sync::Mutex::new(Some(run)),
            manager: self.session_manager.clone(),
            registry: self.registry.clone(),
            entry,
            billing,
            accounting: self.accounting.clone()?,
            history: self.workflow_history.as_ref()?.as_ref().ok()?.clone(),
            owner: attempt?.identity.clone(),
            meta: meta.clone(),
            fingerprint: fp,
            backend: backend.clone(),
            abort: abort.clone(),
        }))
    }
}

// This view exists only inside one translator turn. Session lifecycle and cleanup
// continue to use the original backend. Nothing before the provider poll is dispatch.
type ProviderLeg = (
    Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
    Arc<dyn TerminalEvidenceSink>,
);
type ProviderPollPermit = Option<tokio::sync::OwnedMutexGuard<()>>;
type ProviderPollGuard = Arc<dyn Fn() -> Result<ProviderPollPermit, BridgeError> + Send + Sync>;
pub struct ProviderPollBackend {
    guard: std::sync::Mutex<Option<ProviderPollGuard>>,
    inner: Arc<dyn AgentBackend>,
    observed: Arc<AtomicBool>,
    pending: std::sync::Mutex<Option<Box<dyn FnOnce() -> ProviderLeg + Send>>>,
    leg: std::sync::OnceLock<ProviderLeg>,
    served_binding: Option<(EvidenceCapability, TurnEvidenceBinding)>,
    evidence: Arc<dyn TerminalEvidenceSink>,
    effects: Arc<AtomicBool>,
}
impl ProviderPollBackend {
    pub fn set_poll_guard(&self, guard: ProviderPollGuard) {
        *self.guard.lock().unwrap() = Some(guard);
    }
    pub fn poll_observation(&self) -> Arc<AtomicBool> {
        self.observed.clone()
    }
    fn validate(&self) -> Result<ProviderPollPermit, BridgeError> {
        self.guard
            .lock()
            .unwrap()
            .as_ref()
            .map_or(Ok(None), |guard| guard())
    }
    pub fn resolve_terminal(&self) -> Option<TerminalResolution> {
        if !self.observed() || self.capability() != EvidenceCapability::V1 {
            return None;
        }
        self.close();
        let (completeness, producer, final_presence, drained) = self.observation();
        Some(resolve_terminal(TerminalObservation {
            capability: self.capability(),
            completeness,
            producer,
            final_presence,
            prompt_rpc: PromptRpcObservation::Resolved,
            ordered_notifications_drained: drained,
            deliverable_final_present: self.deliverable_final_present(),
            child_liveness: self.child_liveness(),
        }))
    }

    pub fn observed(&self) -> bool {
        self.observed.load(Ordering::Acquire)
    }
    pub fn retain_replay_effects(&self, failure: &mut AccountingFailureV1) {
        if self.effects.load(Ordering::Relaxed) {
            failure.replay.effects = bridge_core::routing::ExclusionEvidenceV1::Present;
        }
    }
    async fn poll_provider<F>(&self, future: F) -> Result<BackendStream, BridgeError>
    where
        F: std::future::Future<Output = Result<BackendStream, BridgeError>> + Send,
    {
        bridge_core::provider_poll::poll_provider_v1(
            future,
            &self.observed,
            || self.validate(),
            || {
                if let Some(register) = self.pending.lock().unwrap().take() {
                    let _ = self.leg.set(register());
                }
            },
        )
        .await
    }

    fn evidence(&self) -> &dyn TerminalEvidenceSink {
        self.leg
            .get()
            .map_or(self.evidence.as_ref(), |leg| leg.1.as_ref())
    }
}
#[async_trait::async_trait]
impl AgentBackend for ProviderPollBackend {
    async fn prompt(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        self.poll_provider(self.inner.prompt(session, parts)).await
    }
    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        mut observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        self.poll_provider(async {
            if let Some((activity, sink)) = self.leg.get() {
                // Preserve the source recorder when no multi-provider leg is armed.
                observers.activity = Arc::new(ReplayActivity {
                    inner: activity.clone(),
                    effects: self.effects.clone(),
                });
                observers.terminal_evidence = sink.clone();
            } else {
                observers.terminal_evidence = self.evidence.clone();
            }
            self.inner
                .prompt_with_observers(session, parts, observers)
                .await
        })
        .await
    }
    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
        self.inner.cancel(session).await
    }
    fn prefix_attestation_capability(&self) -> PrefixAttestationCapability {
        self.inner.prefix_attestation_capability()
    }
    fn session_catalog(&self, session: &SessionId) -> Option<bridge_core::catalog::AgentCaps> {
        self.inner.session_catalog(session)
    }
}
impl TerminalEvidenceSink for ProviderPollBackend {
    fn declare_capability(&self, capability: EvidenceCapability) {
        self.evidence().declare_capability(capability);
    }
    fn binding(&self) -> Option<TurnEvidenceBinding> {
        self.evidence().binding()
    }
    fn accept(&self, envelope: TurnEvidenceEnvelope) -> EvidenceAcceptance {
        self.evidence().accept(envelope)
    }
    fn reject(&self, disposition: EvidenceCompleteness) {
        self.evidence().reject(disposition);
    }
    fn close(&self) {
        self.evidence().close();
    }
    fn observation(&self) -> (EvidenceCompleteness, ProducerTerminal, FinalPresence, bool) {
        self.evidence().observation()
    }
    fn capability(&self) -> EvidenceCapability {
        self.evidence().capability()
    }
    fn record_child_liveness(&self, liveness: AcpChildLiveness) {
        self.evidence().record_child_liveness(liveness);
    }
    fn child_liveness(&self) -> AcpChildLiveness {
        self.evidence().child_liveness()
    }
    fn record_deliverable_final(&self) {
        self.evidence().record_deliverable_final();
    }
    fn deliverable_final_present(&self) -> bool {
        self.evidence().deliverable_final_present()
    }
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StatusDto {
    Session(SessionStatusDto),
    Task(TaskStatusDto),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct TraceRefs {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<BTreeMap<String, String>>,
}

fn percent_encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b))
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

fn turn_ref(turn_id: &bridge_core::ids::TurnId) -> String {
    format!("/turns/{}", percent_encode_segment(turn_id.as_str()))
}
fn journal_ref(task_id: &TaskId) -> String {
    format!(
        "/tasks/{}/journal.jsonl",
        percent_encode_segment(task_id.as_str())
    )
}
fn artifact_ref(task_id: &TaskId, node: &bridge_core::ids::NodeId) -> String {
    format!(
        "/tasks/{}/artifacts/{}",
        percent_encode_segment(task_id.as_str()),
        percent_encode_segment(node.as_str())
    )
}

#[derive(serde::Serialize)]
pub struct SessionStatusDto {
    pub state: &'static str,
    pub agent: String,
    pub generation: u64,
    pub idle_age_ms: u128,
    pub capabilities: AgentSessionCaps,
    #[serde(with = "bridge_core::orch::served_usage_snapshot")]
    pub usage: UsageSnapshot,
    pub over_threshold: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceRefs>,
}

#[derive(serde::Serialize)]
pub struct TaskStatusDto {
    pub id: TaskId,
    pub workflow: String,
    pub status: &'static str,
    pub result: Option<String>,
    pub error: Option<String>,
    pub updated_ms: i64,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "bridge_core::orch::served_opt_usage_snapshot"
    )]
    pub usage: Option<UsageSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceRefs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<bridge_core::ids::ExecutionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<bridge_core::ids::AttemptId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_ordinal: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_attempt_id: Option<bridge_core::ids::AttemptId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_unavailable: Option<bridge_core::workflow_history::LedgerUnavailableReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_outcome: Option<bridge_core::execution_policy::WorkflowDurableOutcomeV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_trigger: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<bridge_core::task_store::NodeTerminalEvidenceV1>,
}

pub struct DirectAttemptHandle {
    usage: Option<bridge_core::translator::PreparedAccountingTurnV1>,
    barrier: Arc<bridge_core::workflow_history::DirectAttemptBarrier>,
    pub identity: bridge_core::ids::AttemptIdentity,
    observer: Arc<dyn Observer>,
    workflow: &'static str,
    task_class: &'static str,
    surface: &'static str,
    finished: bool,
    fallback_pending: bool,
}

impl DirectAttemptHandle {
    fn barrier_mut(&mut self) -> &mut bridge_core::workflow_history::DirectAttemptBarrier {
        Arc::get_mut(&mut self.barrier)
            .expect("provider-poll callback released before barrier mutation")
    }

    fn stop_observation(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.observer
            .record_workflow(&bridge_core::ports::WorkflowObsEvent::Stopped {
                task_class: self.task_class,
                surface: self.surface,
            });
    }

    pub fn record_activity(
        &mut self,
        phase: bridge_core::attempt_activity::AttemptPhase,
        reason: bridge_core::attempt_activity::ActivityReason,
        advance: u64,
    ) {
        self.barrier_mut().record_activity(phase, reason, advance);
    }

    pub fn activity_recorder(&self) -> Arc<dyn bridge_core::attempt_activity::AttemptRecorder> {
        self.barrier.activity_recorder()
    }

    pub fn terminal_evidence_sink(
        &self,
    ) -> Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink> {
        self.barrier.terminal_evidence_sink()
    }

    fn terminal_evidence_binding(
        &self,
        generation: u64,
        session: &SessionId,
        turn: &bridge_core::ids::TurnId,
    ) -> Result<bridge_core::terminal_evidence::TurnEvidenceBinding, BridgeError> {
        let nonce = bridge_core::attestation::generate_nonce()?;
        Ok(bridge_core::terminal_evidence::TurnEvidenceBinding {
            generation: generation.saturating_add(1),
            session_id: session.as_str().to_string(),
            turn_id: turn.as_str().to_string(),
            attempt_id: self.identity.attempt_id.as_str().to_string(),
            marker_nonce: bridge_core::attestation::nonce_hex(&nonce),
        })
    }

    pub fn prepare_terminal_evidence(
        &self,
        generation: u64,
        session: &SessionId,
        turn: &bridge_core::ids::TurnId,
    ) -> Result<(), BridgeError> {
        self.barrier
            .prepare_terminal_evidence(self.terminal_evidence_binding(generation, session, turn)?);
        Ok(())
    }

    pub fn configure_terminal_evidence(
        &self,
        generation: u64,
        session: &SessionId,
        turn: &bridge_core::ids::TurnId,
    ) -> Result<(), BridgeError> {
        self.barrier.configure_terminal_evidence(
            self.terminal_evidence_binding(generation, session, turn)?,
        );
        Ok(())
    }

    pub fn declare_terminal_evidence(
        &self,
        capability: bridge_core::terminal_evidence::EvidenceCapability,
    ) {
        self.terminal_evidence_sink().declare_capability(capability);
    }

    pub fn configure_malformed_terminal_evidence(&self) {
        self.barrier.configure_malformed_terminal_evidence();
    }

    /// Switch this attempt to the bounded multi-provider terminal projection.
    /// Every subsequently registered leg contributes to one truthful
    /// reached/valid/missing/invalid count; exact producer/final evidence
    /// projects only when exactly one leg was reached.
    pub fn begin_multi_provider_terminal(&mut self) {
        self.barrier_mut().begin_multi_provider_terminal();
    }

    /// Mint one bounded evidence binding for a provider leg of a
    /// multi-provider attempt (the bridge owns the generation floor here).
    pub fn multi_provider_leg_binding(
        &self,
        generation: u64,
        session: &SessionId,
        turn: &bridge_core::ids::TurnId,
    ) -> Result<bridge_core::terminal_evidence::TurnEvidenceBinding, BridgeError> {
        self.terminal_evidence_binding(generation, session, turn)
    }

    /// One bounded observation scope plus one registered terminal-evidence
    /// sink for a reached provider leg.
    pub fn multi_provider_leg(
        &self,
        capability: bridge_core::terminal_evidence::EvidenceCapability,
        binding: Option<bridge_core::terminal_evidence::TurnEvidenceBinding>,
    ) -> (
        Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
        Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink>,
    ) {
        self.barrier.multi_provider_leg(capability, binding)
    }

    /// Served unary uses the same actual-provider-poll authority as MCP.
    pub fn served_provider_observation(
        &self,
        backend: Arc<dyn AgentBackend>,
        session: &SessionId,
        turn: &bridge_core::ids::TurnId,
    ) -> Result<
        (
            Arc<ProviderPollBackend>,
            Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
        ),
        BridgeError,
    > {
        let binding = self.multi_provider_leg_binding(0, session, turn)?;
        let capability = backend.terminal_evidence_capability();
        let effects = Arc::new(AtomicBool::new(false));
        let activity = Arc::new(ReplayActivity {
            inner: self.activity_recorder(),
            effects: effects.clone(),
        });
        Ok((
            Arc::new(ProviderPollBackend {
                guard: Default::default(),
                inner: backend,
                observed: Default::default(),
                pending: Default::default(),
                served_binding: Some((capability, binding)),
                leg: Default::default(),
                evidence: self.terminal_evidence_sink(),
                effects,
            }),
            activity,
        ))
    }

    pub fn retain_provider_resolution(&mut self, resolution: TerminalResolution) {
        self.barrier_mut().retain_provider_resolution(resolution);
    }

    pub fn arm_served_provider(&self, backend: &ProviderPollBackend) {
        let (capability, binding) = backend.served_binding.clone().unwrap();
        let barrier = self.barrier.clone();
        *backend.pending.lock().unwrap() = Some(Box::new(move || {
            barrier.multi_provider_leg(capability, Some(binding))
        }));
    }

    pub fn multi_provider_leg_dispatch_observer(
        &self,
        capability: bridge_core::terminal_evidence::EvidenceCapability,
        binding: Option<bridge_core::terminal_evidence::TurnEvidenceBinding>,
    ) -> bridge_core::ports::ProviderDispatchObserver {
        self.barrier
            .multi_provider_leg_dispatch_observer(capability, binding)
    }

    pub fn seal_child_liveness(
        &mut self,
        liveness: bridge_core::terminal_evidence::AcpChildLiveness,
    ) {
        self.barrier_mut().seal_child_liveness(liveness);
    }

    pub async fn mark_prompt_dispatch(&mut self) -> Result<(), BridgeError> {
        match self.barrier_mut().mark_prompt_dispatch().await {
            Ok(()) => Ok(()),
            Err(error) => {
                let reason = error.reason;
                self.observer.record_workflow(
                    &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason },
                );
                Err(BridgeError::DurableEvidenceUnavailable {
                    reason: reason.as_str(),
                })
            }
        }
    }

    pub async fn finish(
        &mut self,
        outcome: &'static str,
        reason: &'static str,
        degraded: bool,
        cleanup_disposition: &'static str,
    ) -> Result<(), BridgeError> {
        self.finish_with_completeness(outcome, reason, degraded, cleanup_disposition, true)
            .await
    }

    /// Finish the direct attempt and return the exact terminal that became
    /// durable so public result projections cannot reuse pre-resolution state.
    pub async fn finish_resolved(
        &mut self,
        outcome: &'static str,
        reason: &'static str,
        degraded: bool,
        cleanup_disposition: &'static str,
    ) -> Result<bridge_core::workflow_history::AttemptTerminal, BridgeError> {
        self.finish_with_completeness_resolved(outcome, reason, degraded, cleanup_disposition, true)
            .await
    }

    pub async fn finish_with_detached_cleanup(
        &mut self,
        outcome: &'static str,
        reason: &'static str,
        degraded: bool,
        cleanup: crate::dispatch::DetachedWarmCleanup,
    ) -> Result<(), BridgeError> {
        self.finish_with_completeness(outcome, reason, degraded, "pending", true)
            .await?;
        let settlement = self.barrier.cleanup_settlement().map_err(|error| {
            BridgeError::DurableEvidenceUnavailable {
                reason: error.reason.as_str(),
            }
        })?;
        tokio::spawn(async move {
            let disposition = cleanup.settle().await;
            let Some(value) = disposition.as_str() else {
                return;
            };
            match settlement.settle(value).await {
                Ok(bridge_core::workflow_history::TerminalWrite::Applied)
                | Ok(bridge_core::workflow_history::TerminalWrite::Replayed) => {}
                Ok(bridge_core::workflow_history::TerminalWrite::Conflict) | Err(_) => {
                    tracing::warn!(
                        cleanup_disposition = value,
                        "direct pending cleanup settlement failed"
                    );
                }
            }
        });
        Ok(())
    }

    pub async fn finish_with_completeness(
        &mut self,
        outcome: &'static str,
        reason: &'static str,
        degraded: bool,
        cleanup_disposition: &'static str,
        telemetry_complete: bool,
    ) -> Result<(), BridgeError> {
        self.finish_with_completeness_resolved(
            outcome,
            reason,
            degraded,
            cleanup_disposition,
            telemetry_complete,
        )
        .await
        .map(|_| ())
    }

    pub async fn finish_with_completeness_resolved(
        &mut self,
        outcome: &'static str,
        reason: &'static str,
        degraded: bool,
        cleanup_disposition: &'static str,
        telemetry_complete: bool,
    ) -> Result<bridge_core::workflow_history::AttemptTerminal, BridgeError> {
        match self
            .barrier_mut()
            .finish(
                outcome,
                reason,
                degraded,
                cleanup_disposition,
                telemetry_complete,
            )
            .await
        {
            Ok((bridge_core::workflow_history::TerminalWrite::Applied, terminal)) => {
                self.finished = true;
                self.observer
                    .record_workflow(&bridge_core::ports::WorkflowObsEvent::Finished {
                        attempt_id: &self.identity.attempt_id,
                        workflow: self.workflow,
                        task_class: self.task_class,
                        surface: self.surface,
                        policy: "r2f0a",
                        outcome: terminal.outcome.as_str(),
                        telemetry_complete: terminal.telemetry_complete,
                        work_seconds: terminal.work_ms as f64 / 1000.0,
                        end_to_end_seconds: terminal.end_to_end_ms as f64 / 1000.0,
                    });
                Ok(terminal)
            }
            Ok((bridge_core::workflow_history::TerminalWrite::Replayed, terminal)) => {
                self.stop_observation();
                Ok(terminal)
            }
            Ok((bridge_core::workflow_history::TerminalWrite::Conflict, _)) => {
                unreachable!("the shared direct barrier maps conflicts to a typed error")
            }
            Err(error) => {
                if error.reason == bridge_core::workflow_history::LedgerUnavailableReason::Collision
                {
                    // A conflicting durable terminal belongs to the same admitted
                    // attempt but cannot be represented as our Finished sample.
                    // Balance the admission exactly once so the in-flight gauge
                    // cannot remain permanently elevated.
                    self.stop_observation();
                }
                self.observer.record_workflow(
                    &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable {
                        reason: error.reason,
                    },
                );
                Err(BridgeError::DurableEvidenceUnavailable {
                    reason: error.reason.as_str(),
                })
            }
        }
    }
}

impl Drop for DirectAttemptHandle {
    fn drop(&mut self) {
        self.stop_observation();
    }
}

pub type WorkflowHistorySelection = Result<
    Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
    bridge_core::workflow_history::LedgerUnavailableReason,
>;

/// Mandatory coordinator-owned admission for every direct execution surface.
/// Callers may select their durable store before constructing a full coordinator
/// instance, but admission, dispatch uncertainty, terminalization, and
/// conservative drop behavior remain one shared state machine.
#[allow(clippy::too_many_arguments)]
pub async fn admit_direct_attempt_with_history(
    selection: WorkflowHistorySelection,
    observer: Arc<dyn Observer>,
    identity: bridge_core::ids::AttemptIdentity,
    surface: bridge_core::workflow_history::ExecutionSurface,
    workflow: &'static str,
    task_class: &'static str,
    workload_fingerprint: String,
    workload_fingerprint_complete: bool,
    started_ms: i64,
    abort_reason: &'static str,
) -> Result<DirectAttemptHandle, BridgeError> {
    use bridge_core::workflow_history::{DirectAttemptBarrier, ExecutionSurface};

    if identity.ordinal != 0 || identity.parent_attempt_id.is_some() {
        return Err(BridgeError::InvalidRequest {
            field: "attempt linkage",
        });
    }
    if !(matches!(
        surface,
        ExecutionSurface::DirectUnary | ExecutionSurface::Mcp | ExecutionSurface::Smoke
    ) || surface == ExecutionSurface::Other && task_class == "a2a_stream")
    {
        return Err(BridgeError::InvalidRequest {
            field: "direct execution surface",
        });
    }
    let store = match selection {
        Ok(store) => store,
        Err(reason) => {
            observer.record_workflow(
                &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason },
            );
            return Err(BridgeError::DurableEvidenceUnavailable {
                reason: reason.as_str(),
            });
        }
    };
    let task = TaskId::parse(identity.execution_id.as_str().to_owned())?;
    let reservation = bridge_core::workflow_history::AttemptReservation {
        identity: identity.clone(),
        task_id: Some(task),
        workflow: workflow.into(),
        task_class: task_class.into(),
        surface,
        policy: "r2f0a".into(),
        workload_fingerprint,
        started_ms,
        workload_fingerprint_complete,
        prompt_acceptance: "not_dispatched".into(),
        pinned: false,
    };
    let barrier = match DirectAttemptBarrier::admit(store, reservation, abort_reason).await {
        Ok(barrier) => barrier,
        Err(error) => {
            observer.record_workflow(
                &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable {
                    reason: error.reason,
                },
            );
            return Err(BridgeError::DurableEvidenceUnavailable {
                reason: error.reason.as_str(),
            });
        }
    };
    observer.record_workflow(&bridge_core::ports::WorkflowObsEvent::Started {
        task_class,
        surface: surface.as_str(),
    });
    Ok(DirectAttemptHandle {
        usage: None,
        barrier: Arc::new(barrier),
        identity,
        observer,
        workflow,
        task_class,
        surface: surface.as_str(),
        finished: false,
        fallback_pending: false,
    })
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct WorkflowLocator {
    pub task_id: TaskId,
    pub execution_id: bridge_core::ids::ExecutionId,
    pub attempt_id: bridge_core::ids::AttemptId,
    pub attempt_ordinal: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_attempt_id: Option<bridge_core::ids::AttemptId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_unavailable: Option<bridge_core::workflow_history::LedgerUnavailableReason>,
}

pub struct TurnOutput {
    pub text: String,
    pub stop_reason: String,
    pub context: ContextId,
}

#[cfg(test)]
#[derive(Default, Clone)]
struct NoopObserver;

#[cfg(test)]
impl Observer for NoopObserver {
    fn record(&self, _e: &ObsEvent<'_>) {}
}

impl From<&crate::session_manager::SessionStatusInfo> for SessionStatusDto {
    fn from(info: &crate::session_manager::SessionStatusInfo) -> Self {
        Self {
            state: info.state,
            agent: info.agent.clone(),
            generation: info.generation,
            idle_age_ms: info.idle_age_ms,
            capabilities: info.capabilities.clone(),
            usage: info.usage.clone(),
            over_threshold: info.over_threshold,
            trace: None,
        }
    }
}

impl From<&TaskRecord> for TaskStatusDto {
    fn from(rec: &TaskRecord) -> Self {
        Self {
            id: rec.id.clone(),
            workflow: rec.workflow.clone(),
            status: rec.status.as_str(),
            result: rec.result.clone(),
            error: rec.error.clone(),
            updated_ms: rec.updated_ms,
            usage: None,
            trace: None,
            execution_id: None,
            attempt_id: None,
            attempt_ordinal: None,
            parent_attempt_id: None,
            telemetry_unavailable: None,
            workflow_outcome: None,
            policy_trigger: None,
            nodes: Vec::new(),
        }
    }
}

/// The stable Rust service API. ONE owner of the orchestration state; A2A/CLI/MCP are thin adapters
/// over it. Concrete struct (one impl, no trait).
pub struct Coordinator {
    accounting: Option<bridge_core::accounting::AccountingV1>,
    mcp_fallback: Vec<bridge_core::routing::FrozenFallbackChainV1>,
    fallback_entries: HashMap<AgentId, Arc<bridge_core::domain::AgentEntry>>,
    pub session_manager: Arc<crate::session_manager::SessionManager>,
    executor: Option<Arc<WorkflowExecutor>>,
    workflows: Arc<HashMap<WorkflowId, Arc<WorkflowGraph>>>,
    task_store: Arc<dyn TaskStore>,
    session_store: Arc<dyn SessionStore>,
    policy: Arc<dyn PolicyEngine>,
    registry: Arc<dyn AgentRegistry>,
    bindings: Arc<Mutex<HashMap<TaskId, TaskBinding>>>,
    progress_hubs: Arc<Mutex<HashMap<TaskId, Arc<TaskProgressHub>>>>,
    workflow_cancels: Arc<Mutex<HashMap<TaskId, CancellationToken>>>,
    workflow_runs: Arc<Mutex<HashMap<ContextId, CancellationToken>>>,
    permission_registry: Option<Arc<PermissionRegistry>>,
    clock: Arc<dyn Clock>,
    allowed_cwd_root: Option<SessionCwd>,
    batch: Option<BatchRuntime>,
    observer: Arc<dyn Observer>,
    resume_attempt_cap: u32,
    trace_refs_enabled: bool,
    max_task_turns: usize,
    workflow_history: Option<
        Result<
            Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
            bridge_core::workflow_history::LedgerUnavailableReason,
        >,
    >,
    workflow_admission: Option<Arc<bridge_workflow::admission::WorkflowAdmissionV1>>,
}

pub fn apply_permit(reg: &PermissionRegistry, p: &PermitParams) -> bool {
    if matches!(p.decision, PermitDecision::Escalate { .. }) {
        return false;
    }
    let key = PermKey {
        context_id: p.context.clone(),
        generation: p.generation,
        op: p.op.clone(),
        request_id: p.request_id.clone(),
    };
    reg.resolve(&key, PermissionResolution::Decided(p.decision.clone()))
}

impl Coordinator {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_manager: Arc<crate::session_manager::SessionManager>,
        executor: Option<Arc<WorkflowExecutor>>,
        workflows: Arc<HashMap<WorkflowId, Arc<WorkflowGraph>>>,
        task_store: Arc<dyn TaskStore>,
        session_store: Arc<dyn SessionStore>,
        policy: Arc<dyn PolicyEngine>,
        registry: Arc<dyn AgentRegistry>,
        clock: Arc<dyn Clock>,
        allowed_cwd_root: Option<SessionCwd>,
        batch: Option<BatchRuntime>,
        observer: Arc<dyn Observer>,
        resume_attempt_cap: u32,
    ) -> Self {
        Self {
            accounting: None,
            mcp_fallback: Vec::new(),
            fallback_entries: HashMap::new(),
            session_manager,
            executor,
            workflows,
            task_store,
            session_store,
            policy,
            registry,
            bindings: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            workflow_runs: Arc::new(Mutex::new(HashMap::new())),
            permission_registry: None,
            clock,
            allowed_cwd_root,
            batch,
            observer,
            resume_attempt_cap,
            trace_refs_enabled: false,
            max_task_turns: 512,
            workflow_history: Some(Err(
                bridge_core::workflow_history::LedgerUnavailableReason::Open,
            )),
            workflow_admission: None,
        }
    }

    #[must_use]
    pub fn with_accounting(mut self, accounting: bridge_core::accounting::AccountingV1) -> Self {
        if accounting.budget_policy.is_some() {
            assert_eq!(
                self.session_manager.has_live_contexts().now_or_never(),
                Some(false),
                "cannot attach a budget policy to a non-empty or locked session manager"
            );
        }
        self.accounting = Some(accounting);
        self
    }

    pub fn has_budget_policy(&self) -> bool {
        self.accounting
            .as_ref()
            .is_some_and(|a| a.budget_policy.is_some())
    }

    pub fn refuse_governed_unsupported_route(&self) -> Result<(), BridgeError> {
        if self.has_budget_policy() {
            return Err(BridgeError::BudgetRefused {
                refusal: Box::new(bridge_core::governance::BudgetRefusalV1::new(
                    bridge_core::governance::BudgetRefusalReasonV1::UnsupportedRoute,
                )),
            });
        }
        Ok(())
    }

    /// Operator declarations only. Snapshot reads do not resolve or probe targets.
    #[must_use]
    pub fn with_mcp_fallback(
        mut self,
        chains: Vec<bridge_core::routing::FrozenFallbackChainV1>,
    ) -> Self {
        for candidate in chains
            .iter()
            .flat_map(|c| std::iter::once(&c.source).chain(&c.steps))
        {
            if let Some(entry) = self.registry.entry_snapshot(&candidate.agent) {
                self.fallback_entries.insert(candidate.agent.clone(), entry);
            }
        }
        self.mcp_fallback = chains;
        self
    }

    /// Caller must also exclude retained contexts and existing task/session state.
    pub fn freeze_direct_fallback(
        &self,
        agent: &AgentId,
        overrides: &AgentOverride,
        cwd: Option<&SessionCwd>,
    ) -> Option<bridge_core::fallback_runtime::FrozenFallbackInvocationV1> {
        if self.has_budget_policy() || !self.registry.supports_admitted_resolution() {
            return None;
        }
        let source = self
            .mcp_fallback
            .iter()
            .find(|c| &c.source.agent == agent)
            .and_then(|c| self.bind_fallback_candidate(&c.source, overrides, cwd))?;
        bridge_core::fallback_runtime::FrozenFallbackInvocationV1::freeze(
            self.mcp_fallback.clone(),
            source,
        )
    }

    pub fn bind_fallback_candidate(
        &self,
        declared: &bridge_core::routing::FallbackCandidateV1,
        overrides: &AgentOverride,
        cwd: Option<&SessionCwd>,
    ) -> Option<bridge_core::routing::FallbackCandidateV1> {
        self.bind_fallback_entry(declared, overrides, cwd)
            .map(|(_, effective, _)| effective)
    }
    pub fn admit_served_candidate(
        &self,
        declared: &bridge_core::routing::FallbackCandidateV1,
        overrides: &AgentOverride,
        cwd: Option<&SessionCwd>,
    ) -> Option<Arc<bridge_core::domain::AgentEntry>> {
        self.admit_served_candidate_with_billing(declared, overrides, cwd)
            .map(|(entry, _)| entry)
    }

    pub fn admit_served_candidate_with_billing(
        &self,
        declared: &bridge_core::routing::FallbackCandidateV1,
        overrides: &AgentOverride,
        cwd: Option<&SessionCwd>,
    ) -> Option<(
        Arc<bridge_core::domain::AgentEntry>,
        Option<bridge_core::accounting::BillingSnapshotV1>,
    )> {
        self.bind_fallback_entry(declared, overrides, cwd)
            .filter(|(_, effective, _)| effective == declared)
            .map(|(entry, _, billing)| (entry, billing))
    }

    fn bind_fallback_entry(
        &self,
        declared: &bridge_core::routing::FallbackCandidateV1,
        overrides: &AgentOverride,
        cwd: Option<&SessionCwd>,
    ) -> Option<(
        Arc<bridge_core::domain::AgentEntry>,
        bridge_core::routing::FallbackCandidateV1,
        Option<bridge_core::accounting::BillingSnapshotV1>,
    )> {
        let frozen = self.fallback_entries.get(&declared.agent)?;
        let (current, billing) = match self.registry.bind_entry_use(&declared.agent) {
            Some(bound) => {
                let billing = bound.billing_snapshot().cloned();
                (bound.entry, billing)
            }
            None => (self.registry.entry_snapshot(&declared.agent)?, None),
        };
        // Refuse authority drift since composition, without resolving the adapter.
        if current.kind != frozen.kind
            || current.cmd != frozen.cmd
            || current.args != frozen.args
            || current.sandbox != frozen.sandbox
            || current.cwd != frozen.cwd
            || current.session_cwd != frozen.session_cwd
            || current.mcp != frozen.mcp
            || current.mcp_delivery != frozen.mcp_delivery
            || current.extensions != frozen.extensions
            || current.base_url != frozen.base_url
            || current.api_key_env != frozen.api_key_env
            || current.model_provider != frozen.model_provider
        {
            return None;
        }
        let config = bridge_core::domain::effective_config(&current, Some(overrides));
        let mut effective = declared.clone();
        effective.model = config.model?;
        effective.posture.mode = config.mode;
        if let Some(cwd) = cwd {
            effective.posture.session_cwd = cwd.as_str().to_string();
        }
        Some((current, effective, billing))
    }

    pub async fn prepare_usage(
        &self,
        owner: bridge_core::ids::AttemptIdentity,
        agent: &AgentId,
        overrides: Option<&AgentOverride>,
        retained: Option<&ContextId>,
        kind: &str,
        node: Option<String>,
    ) -> Result<Option<bridge_core::translator::PreparedAccountingTurnV1>, BridgeError> {
        if self.accounting.is_none() {
            return Ok(None);
        }
        let retained_requested = retained.is_some();
        let retained = match retained {
            Some(ctx) => self
                .session_manager
                .fork_selection(ctx, None)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let (agent, config, billing) = match retained {
            Some(selection) => {
                let billing = selection.billing_snapshot().cloned();
                (
                    selection.agent.as_str().to_owned(),
                    Some(selection.config),
                    billing,
                )
            }
            None if retained_requested => ("unknown".into(), None, None),
            None => match self.registry.bind_entry_use(agent) {
                Some(bound) => {
                    let billing = bound.billing_snapshot().cloned();
                    (
                        agent.as_str().to_owned(),
                        Some(bridge_core::domain::effective_config(
                            &bound.entry,
                            overrides,
                        )),
                        billing,
                    )
                }
                None => (
                    agent.as_str().to_owned(),
                    self.registry
                        .entry_snapshot(agent)
                        .map(|entry| bridge_core::domain::effective_config(&entry, overrides)),
                    None,
                ),
            },
        };
        self.prepare_usage_selection_with_billing(
            owner,
            agent,
            config,
            kind,
            node,
            billing.as_ref(),
        )
        .await
    }

    pub async fn prepare_usage_selection(
        &self,
        owner: bridge_core::ids::AttemptIdentity,
        agent: String,
        config: Option<bridge_core::domain::EffectiveConfig>,
        kind: &str,
        node: Option<String>,
    ) -> Result<Option<bridge_core::translator::PreparedAccountingTurnV1>, BridgeError> {
        self.prepare_usage_selection_with_billing(owner, agent, config, kind, node, None)
            .await
    }

    pub async fn prepare_usage_selection_with_billing(
        &self,
        owner: bridge_core::ids::AttemptIdentity,
        agent: String,
        config: Option<bridge_core::domain::EffectiveConfig>,
        kind: &str,
        node: Option<String>,
        billing: Option<&bridge_core::accounting::BillingSnapshotV1>,
    ) -> Result<Option<bridge_core::translator::PreparedAccountingTurnV1>, BridgeError> {
        if kind == "fanout_local" {
            self.refuse_governed_unsupported_route()?;
        }
        let Some(accounting) = &self.accounting else {
            return Ok(None);
        };
        let mut accounting = accounting.clone();
        if accounting.budget_policy.is_some() {
            accounting.budget_context = Some(bridge_core::governance::BudgetContextV1 {
                request: bridge_core::governance::BudgetRequestIdV1::Execution(
                    owner.execution_id.clone(),
                ),
                workflow_run: None,
            });
        }
        let selection = bridge_core::translator::AccountingSelectionV1::new(
            owner,
            bridge_core::accounting::UsageAttributionV1 {
                agent,
                node,
                effective_model: config.as_ref().and_then(|c| c.model.clone()),
                effective_effort: config
                    .as_ref()
                    .and_then(|c| c.effort.map(|e| format!("{e:?}").to_ascii_lowercase())),
                effective_mode: config.and_then(|c| c.mode),
                attempt_kind: kind.into(),
                ..Default::default()
            },
        )?;
        selection
            .start_with_billing(&accounting, billing)
            .await
            .map(Some)
    }

    #[must_use]
    pub fn with_workflow_admission(
        mut self,
        admission: Arc<bridge_workflow::admission::WorkflowAdmissionV1>,
    ) -> Self {
        self.workflow_admission = Some(admission);
        self
    }

    #[must_use]
    pub fn with_workflow_history(
        mut self,
        history: Result<
            Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
            bridge_core::workflow_history::LedgerUnavailableReason,
        >,
    ) -> Self {
        self.workflow_history = Some(history);
        self
    }

    #[must_use]
    pub fn with_trace_refs_config(mut self, enabled: bool, max_task_turns: usize) -> Self {
        self.trace_refs_enabled = enabled;
        self.max_task_turns = max_task_turns;
        self
    }

    #[must_use]
    pub fn with_permission_registry(mut self, reg: Arc<PermissionRegistry>) -> Self {
        self.permission_registry = Some(reg);
        self
    }

    // ---- Shared-state accessors (#10 D2) ----
    // The A2A adapter (`bridge-a2a-inbound`, a SEPARATE crate) adopts these SAME
    // Arc instances so turn-lifecycle STATE has ONE owner. Because the adapter is
    // cross-crate, these must be `pub` (not `pub(crate)`). Each returns a clone of
    // the owned Arc — Arc identity is preserved, so a mutation on either surface is
    // visible to both. Build the Coordinator FIRST, then the adapter adopts from it.

    pub fn task_store(&self) -> Arc<dyn TaskStore> {
        self.task_store.clone()
    }
    pub fn session_store(&self) -> Arc<dyn SessionStore> {
        self.session_store.clone()
    }
    pub fn registry(&self) -> Arc<dyn AgentRegistry> {
        self.registry.clone()
    }
    pub fn policy(&self) -> Arc<dyn PolicyEngine> {
        self.policy.clone()
    }
    pub fn executor(&self) -> Option<Arc<WorkflowExecutor>> {
        self.executor.clone()
    }
    pub fn workflows(&self) -> Arc<HashMap<WorkflowId, Arc<WorkflowGraph>>> {
        self.workflows.clone()
    }
    pub fn bindings(&self) -> Arc<Mutex<HashMap<TaskId, TaskBinding>>> {
        self.bindings.clone()
    }
    pub fn workflow_cancels(&self) -> Arc<Mutex<HashMap<TaskId, CancellationToken>>> {
        self.workflow_cancels.clone()
    }
    pub fn workflow_runs(&self) -> Arc<Mutex<HashMap<ContextId, CancellationToken>>> {
        self.workflow_runs.clone()
    }
    pub fn progress_hubs(&self) -> Arc<Mutex<HashMap<TaskId, Arc<TaskProgressHub>>>> {
        self.progress_hubs.clone()
    }
    pub fn permission_registry(&self) -> Option<Arc<PermissionRegistry>> {
        self.permission_registry.clone()
    }
    pub fn batch(&self) -> Option<BatchRuntime> {
        self.batch.clone()
    }
    pub fn observer(&self) -> Arc<dyn Observer> {
        self.observer.clone()
    }
    pub fn workflow_history(
        &self,
    ) -> Option<
        Result<
            Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
            bridge_core::workflow_history::LedgerUnavailableReason,
        >,
    > {
        self.workflow_history.clone()
    }
    pub fn workflow_admission(
        &self,
    ) -> Option<Arc<bridge_workflow::admission::WorkflowAdmissionV1>> {
        self.workflow_admission.clone()
    }
    pub fn allowed_cwd_root(&self) -> Option<SessionCwd> {
        self.allowed_cwd_root.clone()
    }

    // ---- By-reference accessors (#10 slice 7) ----
    // The clone accessors above are for adoption/identity; the A2A adapter's handlers
    // read these in-place (e.g. `bindings().lock().await`, `registry().resolve(...)`),
    // where a cloned temporary would be dropped while borrowed. These borrow the owned
    // Arc from the Coordinator the adapter holds behind its own `Arc<Coordinator>`.
    pub fn registry_ref(&self) -> &Arc<dyn AgentRegistry> {
        &self.registry
    }
    pub fn workflow_history_ref(
        &self,
    ) -> &Option<
        Result<
            Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
            bridge_core::workflow_history::LedgerUnavailableReason,
        >,
    > {
        &self.workflow_history
    }
    pub fn policy_ref(&self) -> &Arc<dyn PolicyEngine> {
        &self.policy
    }
    pub fn task_store_ref(&self) -> &Arc<dyn TaskStore> {
        &self.task_store
    }
    pub fn executor_ref(&self) -> &Option<Arc<WorkflowExecutor>> {
        &self.executor
    }
    pub fn workflows_ref(&self) -> &Arc<HashMap<WorkflowId, Arc<WorkflowGraph>>> {
        &self.workflows
    }
    pub fn permission_registry_ref(&self) -> &Option<Arc<PermissionRegistry>> {
        &self.permission_registry
    }
    pub fn batch_ref(&self) -> &Option<BatchRuntime> {
        &self.batch
    }
    pub fn bindings_ref(&self) -> &Arc<Mutex<HashMap<TaskId, TaskBinding>>> {
        &self.bindings
    }
    pub fn workflow_cancels_ref(&self) -> &Arc<Mutex<HashMap<TaskId, CancellationToken>>> {
        &self.workflow_cancels
    }
    pub fn workflow_runs_ref(&self) -> &Arc<Mutex<HashMap<ContextId, CancellationToken>>> {
        &self.workflow_runs
    }
    pub fn progress_hubs_ref(&self) -> &Arc<Mutex<HashMap<TaskId, Arc<TaskProgressHub>>>> {
        &self.progress_hubs
    }

    /// Build the detached-workflow dependency view over the Coordinator's owned fields.
    fn detached_deps(&self) -> DetachedDeps {
        DetachedDeps {
            task_store: self.task_store.clone(),
            executor: self.executor.clone(),
            workflows: self.workflows.clone(),
            workflow_cancels: self.workflow_cancels.clone(),
            progress_hubs: self.progress_hubs.clone(),
            clock: self.clock.clone(),
            observer: self.observer.clone(),
            workflow_history: self.workflow_history.clone(),
            workflow_admission: self.workflow_admission.clone(),
        }
    }

    pub fn batch_deps(&self) -> Option<BatchDeps> {
        Some(BatchDeps {
            detached: self.detached_deps(),
            runtime: self.batch.clone()?,
            allowed_cwd_root: self.allowed_cwd_root.clone(),
        })
    }

    pub async fn run_batch(&self, p: BatchParams) -> Result<BatchId, BridgeError> {
        self.refuse_governed_unsupported_route()?;
        let bdeps = self.batch_deps().ok_or(BridgeError::InvalidRequest {
            field: "batch (not configured)",
        })?;
        crate::batch::run_batch_with_accounting(&bdeps, p, self.accounting.clone()).await
    }

    pub async fn batch_status(&self, id: &BatchId) -> Result<BatchSummary, BridgeError> {
        let bdeps = self.batch_deps().ok_or(BridgeError::InvalidRequest {
            field: "batch (not configured)",
        })?;
        crate::batch::batch_status(&bdeps, id).await
    }

    pub async fn batch_list(&self, limit: usize) -> Result<Vec<BatchSummary>, BridgeError> {
        let bdeps = self.batch_deps().ok_or(BridgeError::InvalidRequest {
            field: "batch (not configured)",
        })?;
        crate::batch::batch_list(&bdeps, limit).await
    }

    pub async fn cancel_batch(&self, id: &BatchId) -> Result<bool, BridgeError> {
        let bdeps = self.batch_deps().ok_or(BridgeError::InvalidRequest {
            field: "batch (not configured)",
        })?;
        crate::batch::cancel_batch(&bdeps, id).await
    }

    fn mint_context_id(&self) -> ContextId {
        let seq = PROMPT_ID_SEQ.fetch_add(1, Ordering::Relaxed);
        ContextId::parse(format!("ctx-{}-{seq}", self.clock.now_ms()))
            .expect("minted context id is non-empty")
    }

    fn mint_prompt_task_id(&self) -> TaskId {
        let seq = PROMPT_ID_SEQ.fetch_add(1, Ordering::Relaxed);
        TaskId::parse(format!("prompt-{}-{seq}", self.clock.now_ms()))
            .expect("minted task id is non-empty")
    }

    pub fn direct_workload_fingerprint(
        &self,
        agent: &AgentId,
        overrides: Option<&AgentOverride>,
        route_kind: &'static str,
    ) -> (String, bool) {
        // This shape is intentionally request-derived. Reading registry defaults
        // before mandatory attempt admission would let a colliding identity reach
        // registry work. Unknown defaults make the row ineligible for calibration.
        let effort = overrides
            .and_then(|value| value.effort)
            .map(|effort| match effort {
                Effort::Minimal => "minimal",
                Effort::Low => "low",
                Effort::Medium => "medium",
                Effort::High => "high",
                Effort::Xhigh => "xhigh",
                Effort::Max => "max",
            });
        let canonical = serde_json::to_vec(&serde_json::json!({
            "route": route_kind,
            "agent": agent.as_str(),
            "model": overrides.and_then(|value| value.model.as_deref()),
            "effort": effort,
            "mode": overrides.and_then(|value| value.mode.as_deref()),
            "config_known": false,
        }))
        .expect("fixed direct request shape is serializable");
        (
            bridge_core::workflow_history::fingerprint_workload_shape(&canonical),
            false,
        )
    }

    pub async fn admit_direct_attempt(
        &self,
        identity: bridge_core::ids::AttemptIdentity,
        surface: bridge_core::workflow_history::ExecutionSurface,
        task_class: &'static str,
        workload_fingerprint: String,
        workload_fingerprint_complete: bool,
    ) -> Result<DirectAttemptHandle, BridgeError> {
        let selection = self.workflow_history.clone().unwrap_or(Err(
            bridge_core::workflow_history::LedgerUnavailableReason::Open,
        ));
        if let Some(accounting) = self
            .accounting
            .as_ref()
            .filter(|a| a.budget_policy.is_some())
        {
            // Initialize coverage before sampling the new owner's birth time.
            // Dispatch markers invalidate the store's lazy-bootstrap exception.
            accounting.store.ensure_usage_coverage_v1().await?;
        }
        admit_direct_attempt_with_history(
            selection,
            self.observer.clone(),
            identity,
            surface,
            "direct",
            task_class,
            workload_fingerprint,
            workload_fingerprint_complete,
            self.clock.now_ms(),
            "caller_disconnected",
        )
        .await
    }

    /// Compatibility-only service entry used by embedders with no selected history.
    /// Production adapters use `prompt_with_identity_outcome`.
    #[cfg(test)]
    pub async fn prompt(&self, p: OpParams) -> Result<TurnOutput, BridgeError> {
        if matches!(&self.workflow_history, Some(Ok(_))) {
            return Err(BridgeError::InvalidRequest {
                field: "execution_id/attempt_id",
            });
        }
        self.prompt_inner(p, None)
            .await
            .map_err(|failure| failure.surfaced_error())
    }

    /// Compatibility projection; production adapters retain the composite outcome.
    pub async fn prompt_with_identity(
        &self,
        p: OpParams,
        identity: bridge_core::ids::AttemptIdentity,
    ) -> Result<TurnOutput, BridgeError> {
        self.prompt_with_identity_outcome(p, identity)
            .await
            .map_err(|failure| failure.surfaced_error())
    }

    fn mcp_caller_id() -> bridge_core::ids::CallerId {
        bridge_core::ids::CallerId::parse("mcp").expect("fixed mcp caller id is valid")
    }

    /// Preview the extractive cross-provider handoff seed for an idle MCP-owned warm context
    /// without starting a provider turn.
    pub async fn handoff_preview(&self, ctx: &ContextId) -> Result<String, BridgeError> {
        let caller = Self::mcp_caller_id();
        self.session_manager.handoff_preview(ctx, &caller).await
    }

    fn validate_prompt_params(&self, p: &OpParams) -> Result<Option<SessionCwd>, BridgeError> {
        if p.fork_from.is_some() && p.handoff_from.is_some() {
            return Err(BridgeError::InvalidRequest {
                field: "handoff_from",
            });
        }
        if p.handoff_from.is_some()
            && (p.context.is_none()
                || p.agent.is_none()
                || p.skill.is_some()
                || p.workflow.is_some()
                || self.has_budget_policy())
        {
            return Err(BridgeError::InvalidRequest {
                field: "handoff_from",
            });
        }
        if p.fork_from.is_some() && (p.workflow.is_some() || p.skill.is_some()) {
            return Err(BridgeError::ForkRefused {
                reason: bridge_core::error::ForkRefusal::BackendUnsupported,
            });
        }
        p.validate_cwd(self.allowed_cwd_root.as_ref())
            .map_err(|error| {
                if p.fork_from.is_some()
                    && p.cwd
                        .as_deref()
                        .and_then(|raw| SessionCwd::parse(raw).ok())
                        .is_some_and(|parsed| {
                            self.allowed_cwd_root
                                .as_ref()
                                .is_some_and(|root| !parsed.is_under(root))
                        })
                {
                    BridgeError::ForkRefused {
                        reason: bridge_core::error::ForkRefusal::CwdOutsideRoot,
                    }
                } else {
                    error
                }
            })
    }

    pub async fn prompt_with_identity_outcome(
        &self,
        p: OpParams,
        identity: bridge_core::ids::AttemptIdentity,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        let _ = self.validate_prompt_params(&p)?;
        let fingerprint_agent = p.agent.clone().unwrap_or_else(|| {
            AgentId::parse("unresolved").expect("fixed unresolved agent id is valid")
        });
        let route_label = if p.fork_from.is_some() {
            "mcp_fork"
        } else if p.handoff_from.is_some() {
            "mcp_handoff"
        } else {
            "mcp_prompt"
        };
        let overrides = p.agent_override();
        let (fingerprint, fingerprint_complete) =
            self.direct_workload_fingerprint(&fingerprint_agent, Some(&overrides), route_label);
        let attempt = self
            .admit_direct_attempt(
                identity,
                bridge_core::workflow_history::ExecutionSurface::Mcp,
                "direct",
                fingerprint,
                fingerprint_complete,
            )
            .await?;
        self.prompt_inner(p, Some(attempt)).await
    }

    async fn finish_preparation_attempt(
        attempt: Option<&mut DirectAttemptHandle>,
        failure: &mut AccountingFailureV1,
    ) {
        if let Some(attempt) = attempt.filter(|a| !a.fallback_pending) {
            let persistence = attempt
                .finish("failed", "pre_prompt_failure", true, "not_needed")
                .await
                .err();
            if failure.persistence.is_none() {
                failure.persistence = persistence;
            }
        }
    }

    async fn settle_preparation_failure(
        mut attempt: Option<&mut DirectAttemptHandle>,
        error: BridgeError,
    ) -> AccountingFailureV1 {
        let mut failure = AccountingFailureV1::from(error)
            .settle(attempt.as_mut().and_then(|a| a.usage.take()))
            .await;
        Self::finish_preparation_attempt(attempt, &mut failure).await;
        failure
    }

    async fn prompt_inner(
        &self,
        mut p: OpParams,
        mut attempt: Option<DirectAttemptHandle>,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        let cwd = match self.validate_prompt_params(&p) {
            Ok(cwd) => cwd,
            Err(error) => {
                return Err(Self::settle_preparation_failure(attempt.as_mut(), error).await);
            }
        };
        if self.has_budget_policy() {
            let agent = match (&p.agent, &p.fork_from) {
                (Some(explicit), _) => explicit.clone(),
                (None, Some(source)) => self
                    .session_manager
                    .accounting_selection(source)
                    .await
                    .map_or_else(
                        || self.registry.default_id(),
                        |(source_agent, _)| source_agent,
                    ),
                (None, None) => self.registry.default_id(),
            };
            let ctx = p.context.clone().unwrap_or_else(|| self.mint_context_id());
            let claim = match &p.fork_from {
                Some(source) => {
                    self.session_manager
                        .claim_fork_turn_observed(
                            source,
                            &ctx,
                            agent,
                            Some(p.agent_override()),
                            cwd,
                            direct_diagnostic_observer(),
                        )
                        .await
                }
                None => {
                    self.session_manager
                        .claim_turn_observed(
                            &ctx,
                            agent,
                            Some(p.agent_override()),
                            cwd,
                            direct_diagnostic_observer(),
                        )
                        .await
                }
            };
            return self.collect_governed(ctx, p.input, attempt, claim).await;
        }
        if let Some(source) = p.fork_from.clone() {
            return self.prompt_fork_once(&source, p, cwd, &mut attempt).await;
        }
        if let Some(source) = p.handoff_from.clone() {
            return self
                .prompt_handoff_once(&source, p, cwd, &mut attempt)
                .await;
        }
        let agent = p
            .agent
            .clone()
            .unwrap_or_else(|| self.registry.default_id());
        // Existing contexts may carry hidden conversation state. No migration grant.
        let cold = p.context.is_none();
        let mut routing = if cold && attempt.is_some() {
            self.mcp_fallback
                .iter()
                .find(|c| c.source.agent == agent)
                .and_then(|c| {
                    self.bind_fallback_candidate(&c.source, &p.agent_override(), cwd.as_ref())
                })
                .and_then(|source| {
                    bridge_core::fallback_runtime::FrozenFallbackInvocationV1::freeze(
                        self.mcp_fallback.clone(),
                        source,
                    )
                })
        } else {
            None
        };
        if let Some(a) = attempt.as_mut() {
            a.fallback_pending = routing.is_some();
            if a.fallback_pending {
                a.begin_multi_provider_terminal();
            }
        }
        let mut candidate_selected = false;
        let mut result =
            Box::pin(self.prompt_once(p.clone(), &mut attempt, Default::default())).await;
        loop {
            let failure = match result {
                Ok(output) => return Ok(output),
                Err(failure) => failure,
            };
            let transition = routing.take().ok_or(failure.clone()).and_then(|run| {
                run.transition(failure.clone(), false, |next| {
                    let overrides = AgentOverride {
                        model: Some(next.model.clone()),
                        ..p.agent_override()
                    };
                    self.bind_fallback_candidate(next, &overrides, cwd.as_ref())
                        .ok_or(BridgeError::ConfigMismatch {
                            field: "fallback authority",
                        })
                })
            });
            let (run, candidate) = match transition {
                Ok(next) => next,
                Err(mut failure) => {
                    if let Some(a) = attempt.as_mut().filter(|a| a.fallback_pending) {
                        let persistence = a
                            .finish("failed", "prompt_failed", true, failure.cleanup.as_str())
                            .await
                            .err();
                        if candidate_selected {
                            failure.persistence = failure.persistence.or(persistence);
                        } else if let Some(error) = persistence {
                            tracing::warn!(error = ?error, "direct attempt finalization failed after prompt error");
                        }
                    }
                    return Err(failure);
                }
            };
            candidate_selected = true;
            p.agent = Some(candidate.agent);
            p.model = Some(candidate.model);
            p.context = Some(self.mint_context_id());
            let observed = Arc::new(AtomicBool::new(false));
            result = Box::pin(self.prompt_once(p.clone(), &mut attempt, observed.clone())).await;
            // Preparation failures cannot replace the preceding provider failure.
            // Accounting persistence still takes precedence at projection.
            if let Err(setup) = &result {
                if !observed.load(Ordering::Acquire) {
                    let mut original = failure;
                    original.persistence = setup
                        .persistence
                        .clone()
                        .or_else(|| Some(setup.original.clone()));
                    routing = None;
                    result = Err(original);
                }
            }
            if observed.load(Ordering::Acquire) {
                routing = Some(run);
            }
        }
    }

    async fn prompt_fork_once(
        &self,
        source: &ContextId,
        p: OpParams,
        cwd: Option<SessionCwd>,
        attempt: &mut Option<DirectAttemptHandle>,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        let ctx = p.context.clone().unwrap_or_else(|| self.mint_context_id());
        let overrides = p.agent_override();
        let selection = match self
            .session_manager
            .fork_selection(source, Some(&overrides))
            .await
        {
            Ok(Some(selection)) => selection,
            Ok(None) => {
                // Never fall through to unpinned fork checkout: a concurrent mint under `source`
                // during accounting could copy an unpinned session before rejection.
                let fallback_agent = p
                    .agent
                    .clone()
                    .unwrap_or_else(|| self.registry.default_id());
                if let Some(attempt) = attempt.as_mut() {
                    attempt.usage = match self
                        .prepare_usage_selection_with_billing(
                            attempt.identity.clone(),
                            fallback_agent.as_str().to_owned(),
                            None,
                            "direct",
                            None,
                            None,
                        )
                        .await
                    {
                        Ok(usage) => usage,
                        Err(error) => {
                            return Err(
                                Self::settle_preparation_failure(Some(attempt), error).await
                            );
                        }
                    };
                }
                return Err(Self::settle_preparation_failure(
                    attempt.as_mut(),
                    BridgeError::ForkRefused {
                        reason: bridge_core::error::ForkRefusal::SourceNotFound,
                    },
                )
                .await);
            }
            Err(error) => {
                return Err(Self::settle_preparation_failure(attempt.as_mut(), error).await);
            }
        };
        let fork_agent = p.agent.clone().unwrap_or_else(|| selection.agent.clone());
        if let Some(attempt) = attempt.as_mut() {
            attempt.usage = match self
                .prepare_usage_selection_with_billing(
                    attempt.identity.clone(),
                    fork_agent.as_str().to_owned(),
                    Some(selection.config.clone()),
                    "direct",
                    None,
                    selection.billing_snapshot(),
                )
                .await
            {
                Ok(usage) => usage,
                Err(error) => {
                    return Err(Self::settle_preparation_failure(Some(attempt), error).await);
                }
            };
        }
        let diagnostic = direct_diagnostic_observer();
        let turn = match self
            .session_manager
            .checkout_fork_turn_pinned_observed(
                source,
                &ctx,
                fork_agent,
                Some(overrides),
                cwd,
                diagnostic.clone(),
                Some(&selection),
            )
            .await
        {
            Ok(turn) => turn,
            Err(error) => {
                return Err(Self::settle_preparation_failure(attempt.as_mut(), error).await);
            }
        };
        self.collect_turn_observed_with_attempt_and_turn_id(
            ctx,
            turn,
            p.input,
            diagnostic,
            attempt.as_mut(),
            (Self::new_turn_id(), Default::default()),
            None,
            false,
        )
        .await
        .map_err(|mut failure| {
            failure.replay = Default::default();
            failure
        })
    }

    async fn prompt_handoff_once(
        &self,
        source: &ContextId,
        p: OpParams,
        cwd: Option<SessionCwd>,
        attempt: &mut Option<DirectAttemptHandle>,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        let Some(ctx) = p.context.clone() else {
            return Err(Self::settle_preparation_failure(
                attempt.as_mut(),
                BridgeError::InvalidRequest {
                    field: "handoff_from",
                },
            )
            .await);
        };
        let Some(agent) = p.agent.clone() else {
            return Err(Self::settle_preparation_failure(
                attempt.as_mut(),
                BridgeError::InvalidRequest {
                    field: "handoff_from",
                },
            )
            .await);
        };
        let overrides = p.agent_override();
        let caller = Self::mcp_caller_id();
        let plan = match self
            .session_manager
            .plan_handoff(
                &caller,
                source,
                &ctx,
                &agent,
                Some(&overrides),
                cwd.as_ref(),
            )
            .await
        {
            Ok(plan) => plan,
            Err(error) => {
                return Err(Self::settle_preparation_failure(attempt.as_mut(), error).await);
            }
        };
        if let Some(attempt) = attempt.as_mut() {
            attempt.usage = match self
                .prepare_usage_selection_with_billing(
                    attempt.identity.clone(),
                    agent.as_str().to_owned(),
                    Some(plan.config().clone()),
                    "direct",
                    None,
                    plan.billing_snapshot(),
                )
                .await
            {
                Ok(usage) => usage,
                Err(error) => {
                    return Err(Self::settle_preparation_failure(Some(attempt), error).await);
                }
            };
        }
        let diagnostic = direct_diagnostic_observer();
        let turn = match self
            .session_manager
            .checkout_handoff(plan, diagnostic.clone())
            .await
        {
            Ok(turn) => turn,
            Err(error) => {
                return Err(Self::settle_preparation_failure(attempt.as_mut(), error).await);
            }
        };
        self.collect_turn_observed_with_attempt_and_turn_id(
            ctx,
            turn,
            p.input,
            diagnostic,
            attempt.as_mut(),
            (Self::new_turn_id(), Default::default()),
            None,
            true,
        )
        .await
        .map_err(|mut failure| {
            failure.replay = Default::default();
            failure
        })
    }

    async fn prompt_once(
        &self,
        p: OpParams,
        attempt: &mut Option<DirectAttemptHandle>,
        observed: Arc<AtomicBool>,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        let _deferred_cold_bindings = &self.bindings;
        let cwd = p.validate_cwd(self.allowed_cwd_root.as_ref())?;
        let agent = p
            .agent
            .clone()
            .unwrap_or_else(|| self.registry.default_id());
        let ctx = p.context.clone().unwrap_or_else(|| self.mint_context_id());
        let overrides = p.agent_override();
        let pin = if p.context.is_some() {
            self.session_manager
                .retained_selection(&ctx, &overrides)
                .await
                .filter(|pin| {
                    pin.intended.agent == agent
                        && pin.intended.cwd.as_deref() == cwd.as_ref().map(SessionCwd::as_str)
                        && overrides
                            .mode
                            .as_ref()
                            .is_none_or(|m| Some(m) == pin.intended.config.mode.as_ref())
                })
        } else {
            None
        };
        let bound = if pin.is_none() {
            self.registry.bind_entry_use(&agent)
        } else {
            None
        };
        if let Some(attempt) = attempt.as_mut() {
            let usage_result = match (&pin, &bound) {
                (Some(pin), _) => {
                    self.prepare_usage_selection_with_billing(
                        attempt.identity.clone(),
                        agent.as_str().to_owned(),
                        Some(pin.intended.config.clone()),
                        "direct",
                        None,
                        pin.billing_snapshot(),
                    )
                    .await
                }
                (None, Some(bound)) => {
                    self.prepare_usage_selection_with_billing(
                        attempt.identity.clone(),
                        agent.as_str().to_owned(),
                        Some(bridge_core::domain::effective_config(
                            &bound.entry,
                            Some(&overrides),
                        )),
                        "direct",
                        None,
                        bound.billing_snapshot(),
                    )
                    .await
                }
                (None, None) => {
                    if self.registry.supports_admitted_resolution() {
                        // Do not re-bind inside `prepare_usage` after a missing-agent bind miss:
                        // a concurrent reload adding A and replacing it with B would bill A and
                        // execute B. Record an unbound preparation and refuse UnknownAgent below.
                        self.prepare_usage_selection_with_billing(
                            attempt.identity.clone(),
                            agent.as_str().to_owned(),
                            None,
                            "direct",
                            None,
                            None,
                        )
                        .await
                    } else {
                        self.prepare_usage(
                            attempt.identity.clone(),
                            &agent,
                            Some(&overrides),
                            None,
                            "direct",
                            None,
                        )
                        .await
                    }
                }
            };
            attempt.usage = match usage_result {
                Ok(usage) => usage,
                Err(error) => {
                    return Err(Self::settle_preparation_failure(Some(attempt), error).await);
                }
            };
        }
        let diagnostic = direct_diagnostic_observer();
        let checkout = match (pin, bound.as_ref()) {
            (Some(pin), _) => {
                self.session_manager
                    .checkout_retained(&ctx, &pin, diagnostic.clone())
                    .await
            }
            (None, Some(bound)) => {
                self.session_manager
                    .checkout_bound_turn_observed(
                        &ctx,
                        bound,
                        Some(overrides),
                        cwd,
                        diagnostic.clone(),
                    )
                    .await
            }
            (None, None) => {
                if self.registry.supports_admitted_resolution() {
                    Err(BridgeError::UnknownAgent {
                        id: agent.as_str().into(),
                    })
                } else {
                    self.session_manager
                        .checkout_turn_observed(
                            &ctx,
                            agent,
                            Some(overrides),
                            cwd,
                            diagnostic.clone(),
                        )
                        .await
                }
            }
        };
        let turn = match checkout {
            Ok(turn) => turn,
            Err(error) => {
                return Err(Self::settle_preparation_failure(attempt.as_mut(), error).await)
            }
        };
        let stateful = turn.seed.is_some() || !turn.injects.is_empty();
        self.collect_turn_observed_with_attempt_and_turn_id(
            ctx,
            turn,
            p.input,
            diagnostic,
            attempt.as_mut(),
            (Self::new_turn_id(), observed),
            None,
            false,
        )
        .await
        .map_err(|mut failure| {
            if stateful {
                failure.replay = Default::default();
            }
            failure
        })
    }

    /// Continue an EXISTING warm context. Unlike `prompt`, this REUSES the context's stored fingerprint
    /// (agent/config/cwd) instead of re-deriving it from params: the `continue` surface advertises only
    /// `{input, context, model?, effort?}`, so omitted agent/cwd/overrides must NOT be read as a config change (which
    /// `checkout_turn` rejects as `ConfigMismatch`). A context that was never minted → `SessionNotFound`.
    #[cfg(test)]
    pub async fn continue_turn(&self, p: OpParams) -> Result<TurnOutput, BridgeError> {
        if matches!(&self.workflow_history, Some(Ok(_))) {
            return Err(BridgeError::InvalidRequest {
                field: "execution_id/attempt_id",
            });
        }
        self.continue_turn_inner(p, None)
            .await
            .map_err(|failure| failure.surfaced_error())
    }

    /// Compatibility projection; production adapters retain the composite outcome.
    pub async fn continue_turn_with_identity(
        &self,
        p: OpParams,
        identity: bridge_core::ids::AttemptIdentity,
    ) -> Result<TurnOutput, BridgeError> {
        self.continue_turn_with_identity_outcome(p, identity)
            .await
            .map_err(|failure| failure.surfaced_error())
    }

    pub async fn continue_turn_with_identity_outcome(
        &self,
        p: OpParams,
        identity: bridge_core::ids::AttemptIdentity,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        if p.fork_from.is_some() {
            return Err(BridgeError::InvalidRequest { field: "fork_from" }.into());
        }
        if p.handoff_from.is_some() {
            return Err(BridgeError::InvalidRequest {
                field: "handoff_from",
            }
            .into());
        }
        if self.has_budget_policy() && p.context.is_none() {
            return Err(BridgeError::SessionNotFound.into());
        }
        if p.context.is_none() {
            return Err(BridgeError::InvalidRequest { field: "context" }.into());
        }
        let fingerprint_agent =
            AgentId::parse("unresolved").expect("fixed unresolved agent id is valid");
        let (fingerprint, _) =
            self.direct_workload_fingerprint(&fingerprint_agent, None, "mcp_warm_continuation");
        let attempt = self
            .admit_direct_attempt(
                identity,
                bridge_core::workflow_history::ExecutionSurface::Mcp,
                "direct",
                fingerprint,
                false,
            )
            .await?;
        self.continue_turn_inner(p, Some(attempt)).await
    }

    async fn continue_turn_inner(
        &self,
        p: OpParams,
        mut attempt: Option<DirectAttemptHandle>,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        if p.fork_from.is_some() {
            return Err(Self::settle_preparation_failure(
                attempt.as_mut(),
                BridgeError::InvalidRequest { field: "fork_from" },
            )
            .await);
        }
        if p.handoff_from.is_some() {
            return Err(Self::settle_preparation_failure(
                attempt.as_mut(),
                BridgeError::InvalidRequest {
                    field: "handoff_from",
                },
            )
            .await);
        }
        let ctx = p
            .context
            .clone()
            .ok_or(BridgeError::InvalidRequest { field: "context" })?;
        let selection = AgentOverride {
            model: p.model,
            effort: p.effort,
            mode: None,
        };
        if self.has_budget_policy() {
            let claim = self
                .session_manager
                .claim_existing_selection(&ctx, selection)
                .await;
            return self.collect_governed(ctx, p.input, attempt, claim).await;
        }
        let diagnostic = direct_diagnostic_observer();
        let pin = self
            .session_manager
            .retained_selection(&ctx, &selection)
            .await;
        if let Some(attempt) = attempt.as_mut() {
            attempt.usage = match self
                .prepare_usage_selection_with_billing(
                    attempt.identity.clone(),
                    pin.as_ref().map_or_else(
                        || "unknown".into(),
                        |p| p.intended.agent.as_str().to_owned(),
                    ),
                    pin.as_ref().map(|p| p.intended.config.clone()),
                    "direct",
                    None,
                    pin.as_ref().and_then(|p| p.billing_snapshot()),
                )
                .await
            {
                Ok(usage) => usage,
                Err(error) => {
                    return Err(Self::settle_preparation_failure(Some(attempt), error).await);
                }
            };
        }
        let checkout = match pin {
            Some(pin) => {
                self.session_manager
                    .checkout_retained(&ctx, &pin, diagnostic.clone())
                    .await
            }
            None => Err(BridgeError::SessionNotFound),
        };
        let turn = match checkout {
            Ok(turn) => turn,
            Err(error) => {
                return Err(Self::settle_preparation_failure(attempt.as_mut(), error).await)
            }
        };
        // Retained conversation state has no cross-provider equivalence proof.
        self.collect_turn_observed_with_attempt(ctx, turn, p.input, diagnostic, attempt)
            .await
    }

    pub fn direct_preparation_failure(mut failure: AccountingFailureV1) -> AccountingFailureV1 {
        if let BridgeError::BudgetRefused { refusal } = &mut failure.original {
            let persistence = failure.persistence.take();
            if refusal.persistence.is_none() {
                refusal.persistence = persistence.map(Box::new);
            }
        }
        failure
    }

    /// Preserve checked cleanup and terminal persistence independently of the primary refusal.
    pub async fn finish_direct_preparation_failure(
        attempt: Option<&mut DirectAttemptHandle>,
        mut failure: AccountingFailureV1,
        governed: bool,
    ) -> AccountingFailureV1 {
        let outcome = if failure.preparation_exit
            == bridge_core::translator::AccountingPreparationExitV1::Canceled
        {
            "canceled"
        } else {
            "failed"
        };
        if let Some(attempt) = attempt {
            let cleanup = if governed {
                failure.cleanup.as_str()
            } else {
                "not_needed"
            };
            let reason = if governed {
                "pre_prompt_failure"
            } else {
                "prompt_failed"
            };
            let persistence = attempt.finish(outcome, reason, true, cleanup).await.err();
            if failure.persistence.is_none() {
                failure.persistence = persistence;
            }
        }
        Self::direct_preparation_failure(failure)
    }

    pub async fn prepare_direct_claim(
        &self,
        claim: crate::session_manager::GovernedTurnClaim,
        owner: bridge_core::ids::AttemptIdentity,
    ) -> Result<
        (
            crate::session_manager::GovernedTurnClaim,
            bridge_core::translator::PreparedAccountingTurnV1,
        ),
        AccountingFailureV1,
    > {
        let (agent, config) = claim.selection();
        let billing = claim.billing_snapshot().cloned();
        match self
            .prepare_usage_selection_with_billing(
                owner,
                agent.as_str().into(),
                Some(config.clone()),
                "direct",
                None,
                billing.as_ref(),
            )
            .await
        {
            Ok(Some(usage)) => Ok((claim, usage)),
            result => {
                claim.rollback().await?;
                Err(result
                    .err()
                    .unwrap_or(BridgeError::InvalidStateTransition)
                    .into())
            }
        }
    }

    async fn collect_governed(
        &self,
        ctx: ContextId,
        input: String,
        mut attempt: Option<DirectAttemptHandle>,
        claim: Result<crate::session_manager::GovernedTurnClaim, BridgeError>,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        let prepared = async {
            let owner = attempt
                .as_ref()
                .ok_or(BridgeError::InvalidRequest {
                    field: "attempt identity",
                })?
                .identity
                .clone();
            let (claim, usage) = self.prepare_direct_claim(claim?, owner).await?;
            let (claim, usage) = claim.admit(usage).await?;
            claim.apply(usage).await
        }
        .await;
        let dispatch = match prepared {
            Ok(dispatch) => dispatch,
            Err(failure) => {
                return Err(Self::finish_direct_preparation_failure(
                    attempt.as_mut(),
                    failure,
                    true,
                )
                .await);
            }
        };
        if let Some(attempt) = attempt.as_mut() {
            attempt.usage = Some(dispatch.usage);
        }
        self.collect_turn_observed_with_attempt_and_turn_id(
            ctx,
            dispatch.turn,
            input,
            direct_diagnostic_observer(),
            attempt.as_mut(),
            (Self::new_turn_id(), Default::default()),
            Some(dispatch.completion),
            false,
        )
        .await
    }

    pub async fn inject(&self, req: InjectRequest) -> Result<usize, BridgeError> {
        self.session_manager.inject(req).await
    }

    pub async fn permit(&self, p: PermitParams) -> Result<bool, BridgeError> {
        Ok(self
            .permission_registry
            .as_ref()
            .map(|reg| apply_permit(reg, &p))
            .unwrap_or(false))
    }

    fn new_turn_id() -> Result<bridge_core::ids::TurnId, BridgeError> {
        bridge_core::attestation::generate_turn_id()
    }

    fn turn_context_for_warm(
        ctx: &ContextId,
        task: Option<TaskId>,
        turn: &crate::session_manager::WarmTurn,
        turn_id: Result<bridge_core::ids::TurnId, BridgeError>,
    ) -> Result<TurnContext, BridgeError> {
        Ok(TurnContext {
            turn_id: turn_id?,
            session_id: ctx.clone(),
            task_id: task,
            workflow: None,
            node: None,
            attempt: 0,
            agent: turn.agent.as_str().to_string(),
            model: turn.model.clone(),
            effort: turn.effort.clone(),
            mode: turn.mode.clone(),
            prompt_id: None,
            traceparent: None,
        })
    }

    /// Drive ONE warm turn to completion and collect it into a `TurnOutput`. Records usage as a side
    /// effect (excluded from output) and settles the handle on EVERY exit: normal and legacy-owner paths
    /// return to Idle, structured failures expire through the exact cleanup claim, and cancellation uses
    /// the drop fallback if the caller disappears mid-drain. The MCP loop is sequential, but Coordinator
    /// is also a general service API, so a canceled caller must never strand `Running`.
    #[cfg(test)]
    async fn collect_turn(
        &self,
        ctx: ContextId,
        turn: crate::session_manager::WarmTurn,
        input: String,
    ) -> Result<TurnOutput, BridgeError> {
        self.collect_turn_observed(
            ctx,
            turn,
            input,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
        )
        .await
    }

    #[cfg(test)]
    async fn collect_turn_observed(
        &self,
        ctx: ContextId,
        turn: crate::session_manager::WarmTurn,
        input: String,
        diagnostic: Arc<dyn DiagnosticObserver>,
    ) -> Result<TurnOutput, BridgeError> {
        self.collect_turn_observed_with_attempt(ctx, turn, input, diagnostic, None)
            .await
            .map_err(|failure| failure.surfaced_error())
    }

    async fn collect_turn_observed_with_attempt(
        &self,
        ctx: ContextId,
        turn: crate::session_manager::WarmTurn,
        input: String,
        diagnostic: Arc<dyn DiagnosticObserver>,
        mut attempt: Option<DirectAttemptHandle>,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        self.collect_turn_observed_with_attempt_and_turn_id(
            ctx,
            turn,
            input,
            diagnostic,
            attempt.as_mut(),
            (Self::new_turn_id(), Default::default()),
            None,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn collect_turn_observed_with_attempt_and_turn_id(
        &self,
        ctx: ContextId,
        turn: crate::session_manager::WarmTurn,
        input: String,
        diagnostic: Arc<dyn DiagnosticObserver>,
        mut attempt: Option<&mut DirectAttemptHandle>,
        (turn_id, observed): (
            Result<bridge_core::ids::TurnId, BridgeError>,
            Arc<AtomicBool>,
        ),
        completion: Option<WarmCompletionGuard>,
        handoff: bool,
    ) -> Result<TurnOutput, AccountingFailureV1> {
        // The caller has already checked out this exact warm operation. Arm
        // completion before task/turn identity minting or any later fallible
        // setup so an early return cannot strand the handle in Running.
        let completion = completion.unwrap_or_else(|| {
            WarmCompletionGuard::finish_owner(
                self.session_manager.clone(),
                ctx.clone(),
                turn.generation,
                turn.op.clone(),
                turn.expiry_intent.clone(),
                diagnostic.clone(),
            )
        });
        let task = match attempt.as_ref() {
            Some(a) => match TaskId::parse(a.identity.execution_id.as_str().to_string()) {
                Ok(task) => task,
                Err(error) => {
                    return Err(
                        Self::settle_preparation_failure(attempt.as_deref_mut(), error).await,
                    );
                }
            },
            None => self.mint_prompt_task_id(),
        };
        let (obs_ctx, usage) = match bridge_core::translator::settle_usage_preparation_v1(
            Self::turn_context_for_warm(&ctx, Some(task.clone()), &turn, turn_id)
                .map_err(Into::into),
            attempt.as_mut().and_then(|a| a.usage.take()),
        )
        .await
        {
            Ok(pair) => pair,
            Err(mut failure) => {
                Self::finish_preparation_attempt(attempt.as_deref_mut(), &mut failure).await;
                return Err(failure);
            }
        };
        if let Some(attempt) = attempt.as_mut() {
            attempt.usage = usage;
        }
        let started = Instant::now();
        let mut ttft = None;
        let mut last_usage: Option<UsageSnapshot> = None;
        let shared_usage: Arc<std::sync::Mutex<Option<UsageSnapshot>>> =
            Arc::new(std::sync::Mutex::new(None));
        self.observer
            .record(&ObsEvent::TurnStarted { ctx: &obs_ctx });
        let mut finish_guard = TurnFinishGuard {
            observer: self.observer.clone(),
            ctx: obs_ctx.clone(),
            started,
            armed: true,
            usage: shared_usage.clone(),
            completion: Some(completion),
        };

        let prefix_capability = turn.backend.prefix_attestation_capability();
        // Task P: mode is structurally Off until Task F lands the
        // `harvest_sanitization` node config (§4.5/§6; AC 16) — the request
        // stays Disabled, so no prompt contract and no enabled beginTurn.
        let prefix_attestation_request = match prefix_attestation_request_for_capability(
            HarvestSanitizationMode::Off,
            &prefix_capability,
        ) {
            Ok(req) => req,
            Err(error) => {
                return Err(Self::settle_preparation_failure(attempt.as_deref_mut(), error).await);
            }
        };
        let mut parts = if handoff {
            let mut parts = assemble_turn_parts(None, &turn.injects, vec![Part { text: input }]);
            if let Some(seed) = turn.seed.as_deref() {
                parts.insert(
                    0,
                    Part {
                        text: seed.to_owned(),
                    },
                );
            }
            parts
        } else {
            assemble_turn_parts(
                turn.seed.as_deref(),
                &turn.injects,
                vec![Part { text: input }],
            )
        };
        append_attestation_contract_to_last_part(
            &mut parts,
            &prefix_capability,
            &prefix_attestation_request,
        );

        let meta = TurnMeta {
            context_id: ctx.clone(),
            generation: turn.generation.get(),
            op: turn.op.clone(),
            turn_id: obs_ctx.turn_id.clone(),
            // Direct prompts have no per-node config surface (§6):
            // sanitization is permanently Off here.
            requested_mode: HarvestSanitizationMode::Off,
            prefix_attestation_request: prefix_attestation_request.clone(),
            liveness: bridge_core::turn_liveness::TurnLivenessRequestV1::default(),
        };
        let mcp_caller = Self::mcp_caller_id();
        let history_log = self
            .session_manager
            .transcript(&mcp_caller, Some(&meta))
            .await;
        turn.backend
            .configure_turn(&turn.session, meta.clone())
            .await;
        let retained = if turn.seed.is_none()
            && turn.injects.is_empty()
            && !attempt.as_ref().is_some_and(|a| a.fallback_pending)
        {
            self.retained_prompt(Some(&meta), attempt.as_deref(), &turn.backend, &turn.abort)
                .await
        } else {
            None
        };

        let mut pending_leg = None;
        let (activity_recorder, terminal_evidence) = match attempt.as_mut() {
            Some(attempt) if attempt.fallback_pending => {
                let capability = turn.backend.terminal_evidence_capability();
                let (binding, usage) = bridge_core::translator::settle_usage_preparation_v1(
                    attempt
                        .multi_provider_leg_binding(
                            turn.generation.get(),
                            &turn.session,
                            &obs_ctx.turn_id,
                        )
                        .map_err(Into::into),
                    attempt.usage.take(),
                )
                .await?;
                attempt.usage = usage;
                pending_leg = Some((capability, binding));
                (
                    attempt.activity_recorder(),
                    attempt.terminal_evidence_sink(),
                )
            }
            Some(attempt) => {
                if let Err(error) = attempt.prepare_terminal_evidence(
                    turn.generation.get(),
                    &turn.session,
                    &obs_ctx.turn_id,
                ) {
                    return Err(Self::settle_preparation_failure(Some(attempt), error).await);
                }
                let capability = turn.backend.terminal_evidence_capability();
                match capability {
                    bridge_core::terminal_evidence::EvidenceCapability::V1 => {
                        attempt.declare_terminal_evidence(capability);
                    }
                    bridge_core::terminal_evidence::EvidenceCapability::MalformedAdvertisement => {
                        attempt.configure_malformed_terminal_evidence();
                    }
                    bridge_core::terminal_evidence::EvidenceCapability::Unsupported => {}
                }
                (
                    attempt.activity_recorder(),
                    attempt.terminal_evidence_sink(),
                )
            }
            None => (
                Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder)
                    as Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
                Arc::new(bridge_core::terminal_evidence::SharedTurnEvidence::unsupported())
                    as Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink>,
            ),
        };
        let replay_activity = Arc::new(ReplayActivity {
            inner: activity_recorder,
            effects: Arc::new(AtomicBool::new(false)),
        });
        let backend = Arc::new(ProviderPollBackend {
            guard: Default::default(),
            inner: turn.backend.clone(),
            observed,
            pending: std::sync::Mutex::new(None),
            served_binding: None,
            leg: std::sync::OnceLock::new(),
            evidence: terminal_evidence,
            effects: replay_activity.effects.clone(),
        });
        let terminal_evidence: Arc<dyn TerminalEvidenceSink> = backend.clone();
        let translator = match attempt.as_mut().and_then(|a| a.usage.take()) {
            // Main's governed prompt gate pins the exact claimed backend object.
            // Governed turns bypass fallback and need no provider-poll decoration.
            Some(usage) if self.has_budget_policy() => {
                Translator::for_turn(turn.backend.clone(), Some(usage))
            }
            Some(usage) => Translator::for_turn(backend.clone(), Some(usage)),
            None => Translator::new(), // Explicit compatibility entry without installed accounting.
        }
        .with_retained_prompt(retained)
        .with_transcript(history_log);
        let harvest_audit_store: Arc<dyn bridge_core::harvest::HarvestAuditStore> = Arc::new(
            bridge_core::task_store::TaskStoreHarvestAuditStore::new(self.task_store.clone()),
        );
        let mut events = None;
        let mut collected = Vec::new();
        // The backend records genuine provider message/thought deltas through the
        // attempt telemetry port. Translated Status and Artifact events are delivery
        // projections and cannot independently prove provider progress.
        let mut aborted = false;
        loop {
            let ev = tokio::select! {
                    biased;
                    // cancel-tokens F2 (L1 — abort arm FIRST): a force-reset cancelled this turn → stop without
                    // polling events (a pre-first-poll abort means `backend.prompt` never runs → no re-mint).
                    _ = turn.abort.cancelled() => {
                        finish_guard.observe_exit(WarmCompletionExit::Canceled);
                        aborted = true;
                        break;
                    }
                    maybe = async {
                        if events.is_none() {
                            if let Some(attempt) = attempt.as_mut() {
                                attempt.mark_prompt_dispatch().await.map_err(AccountingFailureV1::from)?;
                                if let Some((capability, binding)) = pending_leg.take() {
                                    let barrier = attempt.barrier.clone();
                                    *backend.pending.lock().unwrap() = Some(Box::new(move || {
                                        barrier.multi_provider_leg(capability, Some(binding))
                                    }));
                                }
                            }
                            events = Some(translator.run_observed_with_attempt_telemetry(
                backend.as_ref(),
                self.session_store.as_ref(),
                self.policy.as_ref(),
                &task,
                &turn.session,
                std::mem::take(&mut parts),
                diagnostic.clone(),
                obs_ctx.clone(),
                harvest_audit_store.clone(),
                replay_activity.clone(),
                terminal_evidence.clone(),
            ));
                        }
                        Ok::<_, AccountingFailureV1>(events.as_mut().unwrap().next().await)
                    } => match maybe {
                        Ok(Some(ev)) => ev,
                        Ok(None) => break,
                        Err(error) => {
                            let error = translator.reject_preparation(error).await;
                            finish_guard.observe_exit(WarmCompletionExit::Error(&error.original));
                            collected.push(Err(error));
                            break;
                        }
                    },
                };
            if ttft.is_none() {
                ttft = Some(started.elapsed());
            }
            match &ev {
                Ok(e) if e.kind() == &EventKind::Usage => {
                    if let Some(snap) = e.usage_snapshot() {
                        last_usage = Some(snap.clone());
                        *shared_usage.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(snap.clone());
                        self.session_manager
                            .record_usage(&ctx, turn.generation, &turn.op, snap.clone())
                            .await;
                    }
                    continue;
                }
                Err(error) => {
                    // Arm expiry synchronously at the error observation site,
                    // before collection/formatting or any cleanup await.
                    finish_guard.observe_exit(WarmCompletionExit::Error(&error.original));
                    collected.push(ev);
                }
                Ok(event)
                    if event.kind() == &EventKind::Terminal
                        && event.outcome() == Some(TaskOutcome::Canceled) =>
                {
                    finish_guard.observe_exit(WarmCompletionExit::Canceled);
                    collected.push(ev);
                }
                _ => collected.push(ev),
            }
        }
        // Sample only the exact bridge-owned ACP child before cleanup custody
        // moves. This observation never determines producer disposition.
        terminal_evidence.record_child_liveness(turn.backend.bridge_owned_acp_child_liveness());
        // Drop the translator stream BEFORE finishing (cancels the in-flight backend future on abort).
        drop(events);
        // Release a callback left armed by an accounting refusal before mutating the barrier.
        backend.pending.lock().unwrap().take();
        drop(translator);
        if aborted {
            collected.push(Ok(Event::terminal(TaskOutcome::Canceled)));
        }

        if !aborted && collected.iter().all(Result::is_ok) {
            finish_guard.observe_exit(WarmCompletionExit::Normal);
        }
        // Complete synchronously on the normal/error path. Cancellation before
        // or during this await drops the shared guard/claim and transfers cleanup
        // to the checked unobserved path.
        // Expiry itself cancels the token; sample caller cancellation first.
        let canceled = aborted || turn.abort.is_cancelled();
        let cleanup_result = finish_guard.complete().await;
        finish_guard.disarm();
        let cleanup_disposition = match &cleanup_result {
            Ok(disposition) => disposition.as_str(),
            Err(_) => "failed",
        };

        if let Some(Err(e)) = collected.iter().find(|r| r.is_err()) {
            let outcome = TurnOutcome::Failed(classify_failure(&e.original));
            self.observer.record(&ObsEvent::TurnFinished {
                ctx: &obs_ctx,
                latency: started.elapsed(),
                ttft,
                outcome: &outcome,
            });
            self.observer.record(&ObsEvent::UsageFinalized {
                ctx: &obs_ctx,
                usage: last_usage.as_ref(),
                fin: UsageFinalization::TurnFinal,
            });
            let terminal_persistence = match attempt.as_mut().filter(|a| !a.fallback_pending) {
                Some(attempt) => attempt
                    .finish("failed", "prompt_failed", true, cleanup_disposition)
                    .await
                    .err(),
                None => None,
            };
            if let Some(error) = terminal_persistence {
                // Preserve main's provider-error projection when no fallback ran.
                tracing::warn!(error = ?error, "direct attempt finalization failed after prompt error");
            }
            if self.has_budget_policy() {
                return Err(e.clone()); // Preserve main's governed composite outcome.
            }
            let mut failure = e.clone().with_checked_cleanup(cleanup_result);
            if canceled || replay_activity.effects.load(Ordering::Relaxed) {
                failure.replay.effects = bridge_core::routing::ExclusionEvidenceV1::Present;
            }
            return Err(failure);
        }
        if let Err(error) = cleanup_result {
            if let Some(attempt) = attempt.as_mut().filter(|a| !a.fallback_pending) {
                attempt
                    .finish("failed", "cleanup_failed", true, "failed")
                    .await?;
            }
            return Err(error.into());
        }
        let events: Vec<Event> = collected.into_iter().filter_map(Result::ok).collect();
        let out_text = if let Some(artifact_text) = events
            .iter()
            .rev()
            .find(|e| e.kind() == &EventKind::Artifact)
            .map(|e| e.text().to_string())
        {
            artifact_text
        } else {
            events
                .iter()
                .filter(|e| e.kind() == &EventKind::Status)
                .map(|e| e.text())
                .collect()
        };
        let mut stop_reason = match events.iter().rev().find_map(|e| e.outcome()) {
            Some(TaskOutcome::Canceled) => "cancelled",
            Some(TaskOutcome::Failed) => "failed",
            Some(TaskOutcome::Completed) | None => "completed",
        }
        .to_string();

        let mut outcome = events
            .iter()
            .rev()
            .find_map(|e| {
                (e.kind() == &EventKind::Terminal)
                    .then(|| e.outcome())
                    .flatten()
            })
            .map(|outcome| match outcome {
                TaskOutcome::Completed => TurnOutcome::Success,
                TaskOutcome::Failed => TurnOutcome::Failed(FailureClass::Other),
                TaskOutcome::Canceled => TurnOutcome::Canceled,
            })
            .unwrap_or(TurnOutcome::Success);

        if let Some(attempt) = attempt.as_mut() {
            let (mut terminal_outcome, mut terminal_reason, mut degraded) = match outcome {
                TurnOutcome::Success => ("completed", "completed", false),
                TurnOutcome::Canceled => ("canceled", "canceled", true),
                TurnOutcome::Failed(_) => ("failed", "prompt_failed", true),
            };
            // Resolve this provider's contract before the attempt-wide count projection.
            let leg_resolution = attempt
                .fallback_pending
                .then(|| backend.resolve_terminal())
                .flatten();
            if let Some(resolved) = leg_resolution {
                attempt.retain_provider_resolution(resolved);
                terminal_outcome = resolved.outcome.as_str();
                terminal_reason = resolved.reason.as_str();
                degraded |= terminal_outcome != "completed";
            }
            let terminal = attempt
                .finish_resolved(terminal_outcome, terminal_reason, degraded, "complete")
                .await?;
            stop_reason =
                leg_resolution.map_or(terminal.terminal_reason, |r| r.reason.as_str().into());
            outcome = match terminal.outcome.as_str() {
                "completed" => TurnOutcome::Success,
                "canceled" => TurnOutcome::Canceled,
                _ => TurnOutcome::Failed(FailureClass::Other),
            };
        }

        self.observer.record(&ObsEvent::TurnFinished {
            ctx: &obs_ctx,
            latency: started.elapsed(),
            ttft,
            outcome: &outcome,
        });
        self.observer.record(&ObsEvent::UsageFinalized {
            ctx: &obs_ctx,
            usage: last_usage.as_ref(),
            fin: UsageFinalization::TurnFinal,
        });

        Ok(TurnOutput {
            text: out_text,
            stop_reason,
            context: ctx,
        })
    }

    /// Submit a detached workflow run and return its durable task id.
    ///
    /// This compatibility entry point retains the historical start-on-call
    /// behavior: it mints identity internally, and the detached runner may
    /// begin before the awaiting caller observes the returned task id.
    pub async fn run_workflow(&self, p: OpParams) -> Result<TaskId, BridgeError> {
        Ok(self.run_workflow_inner(p, None).await?.task_id)
    }

    /// Submit a detached workflow under an identity already visible to the
    /// caller and return the exact admitted locator.
    ///
    /// ```compile_fail
    /// # use bridge_coordinator::{params::OpParams, Coordinator};
    /// # async fn optional_identity_is_rejected(coordinator: &Coordinator, p: OpParams) {
    /// let _ = coordinator.run_workflow_with_identity(p, None).await;
    /// # }
    /// ```
    pub async fn run_workflow_with_identity(
        &self,
        p: OpParams,
        identity: bridge_core::ids::AttemptIdentity,
    ) -> Result<WorkflowLocator, BridgeError> {
        self.run_workflow_inner(p, Some(identity)).await
    }

    async fn run_workflow_inner(
        &self,
        p: OpParams,
        supplied_identity: Option<bridge_core::ids::AttemptIdentity>,
    ) -> Result<WorkflowLocator, BridgeError> {
        self.refuse_governed_unsupported_route()?;
        if p.fork_from.is_some() {
            return Err(BridgeError::ForkRefused {
                reason: bridge_core::error::ForkRefusal::BackendUnsupported,
            });
        }
        if p.handoff_from.is_some() {
            return Err(BridgeError::InvalidRequest {
                field: "handoff_from",
            });
        }
        if p.agent.is_some() || p.model.is_some() || p.effort.is_some() || p.mode.is_some() {
            return Err(BridgeError::InvalidRequest {
                field: "agent/model/effort/mode (run_workflow ignores overrides)",
            });
        }
        let wf = p
            .workflow
            .as_deref()
            .ok_or(BridgeError::InvalidRequest { field: "workflow" })?;
        let wf_id = WorkflowId::parse(wf)?;
        let graph = self
            .workflows
            .get(&wf_id)
            .cloned()
            .ok_or(BridgeError::InvalidRequest { field: "workflow" })?;
        let session_cwd = p.validate_cwd(self.allowed_cwd_root.as_ref())?;
        bridge_core::task_spec::validate_input(&p.input)?;

        let identity = match supplied_identity {
            Some(identity) if identity.ordinal == 0 && identity.parent_attempt_id.is_none() => {
                identity
            }
            Some(_) => {
                return Err(BridgeError::InvalidRequest {
                    field: "attempt linkage",
                });
            }
            None => bridge_core::ids::AttemptIdentity::initial()?,
        };
        let admitted = match self.workflow_admission.as_ref() {
            Some(admission) => Some(
                admission
                    .freeze(bridge_workflow::admission::WorkflowAdmissionRequestV1 {
                        attempt_id: identity.attempt_id.clone(),
                        graph: graph.clone(),
                        requested_session_cwd: session_cwd.clone(),
                        policy_invocation:
                            bridge_core::execution_policy::ExecutionPolicyInvocationV1::default(),
                        ledger_admission: self.task_store.workflow_ledger_admission(),
                        // R2f1b: production admission mints no V3 contract (slice-2 brief §5.2).
                        r2f1b: None,
                    })
                    .await?,
            ),
            None => None,
        };
        // Fresh served submissions (A2A and MCP share this entry) bind operator
        // declarations only on affirmative cold, durable, ungoverned admission.
        // Share the local binder and retain its final Arc through persistence,
        // detached composition and the executor's exact-authority check. Neither
        // input, request metadata nor the envelope context participates in chain
        // selection; a context only guards the detached owner's lifetime.
        let admitted = match (admitted, self.workflow_admission.as_ref()) {
            (Some(admitted), Some(admission)) if !self.mcp_fallback.is_empty() => {
                // `refuse_governed_unsupported_route` already rejected a budget policy
                // at entry, so the `has_budget_policy` term is redundant today. It
                // stays so this gate remains correct if that entry check moves.
                let durable = admitted.run_spec.ledger_admission
                    == bridge_core::execution_policy::LedgerAdmissionV1::DurablePrimaryTaskStore;
                if self.executor.is_some() && !self.has_budget_policy() && durable {
                    Some(admission.bind_local_chains(admitted, &self.mcp_fallback)?)
                } else {
                    tracing::warn!(
                        executor = self.executor.is_some(),
                        budget_policy = self.has_budget_policy(),
                        durable_primary_store = durable,
                        "declared fallback chains have no effect: served workflow admission is not affirmative"
                    );
                    Some(admitted)
                }
            }
            (admitted, _) => admitted,
        };
        let workflow_spec_json = match admitted.as_ref() {
            Some(authority) => Some(crate::detached::encode_workflow_run_spec(
                &authority.run_spec,
            )?),
            None => Some(crate::detached::encode_workflow_spec(&graph)),
        };
        let task = TaskId::parse(identity.execution_id.as_str().to_string())?;
        let now = self.clock.now_ms();
        let attempt_started = Instant::now();
        let context = p.context.clone();
        let token = CancellationToken::new();
        if let Some(context) = context.as_ref() {
            let mut runs = self.workflow_runs.lock().await;
            if runs.contains_key(context) {
                return Err(BridgeError::HandleBusy);
            }
            // The context points at the detached owner's token before durable
            // admission. SessionCancel during admission therefore cannot fall
            // into a registration gap, and a concurrent same-context submit
            // refuses before task, ledger, session, workflow, or provider effects.
            runs.insert(context.clone(), token.clone());
        }
        let input = p.input;
        let rec = TaskRecord {
            id: task.clone(),
            workflow: wf_id.as_str().to_string(),
            status: TaskRecordStatus::Working,
            result: None,
            error: None,
            created_ms: now,
            updated_ms: now,
            last_artifact_ms: None,
            input: input.clone(),
            workflow_spec_json,
            resume_attempts: 0,
            session_cwd: admitted
                .is_none()
                .then(|| session_cwd.as_ref().map(|c| c.as_str().to_string()))
                .flatten(),
            batch_id: None,
            item_id: None,
            artifacts_purged_at: None,
        };
        // The primary task row, current locator, and global attempt-identity
        // admission are one transaction. A colliding attempt therefore refuses
        // before provider, workflow, or optional-ledger effects.
        let initial_locator = bridge_core::task_store::TaskAttemptLocator {
            identity: identity.clone(),
            telemetry_unavailable: None,
        };
        if let Err(error) = self
            .task_store
            .create_with_attempt_locator(&rec, &initial_locator)
            .await
        {
            if let Some(context) = context.as_ref() {
                self.workflow_runs.lock().await.remove(context);
            }
            return Err(error);
        }

        let (workload_fingerprint, workload_fingerprint_complete) = match admitted.as_ref() {
            Some(authority) => (authority.run_spec.workload_fingerprint.clone(), true),
            None => bridge_workflow::graph::workload_fingerprint(&graph, self.registry.as_ref()),
        };
        let reservation = bridge_core::workflow_history::AttemptReservation {
            identity: identity.clone(),
            task_id: Some(task.clone()),
            workflow: wf_id.as_str().to_string(),
            task_class: "workflow".into(),
            surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
            policy: if admitted.is_some() { "r2f1a" } else { "r2f0a" }.into(),
            workload_fingerprint,
            started_ms: now,
            workload_fingerprint_complete,
            prompt_acceptance: "not_dispatched".into(),
            pinned: false,
        };
        let structured_reservation = admitted
            .as_ref()
            .map(|authority| {
                crate::detached::structured_history_reservation_v1(
                    reservation.clone(),
                    &authority.run_spec,
                )
            })
            .transpose()?;
        let (history, telemetry_unavailable) = match &self.workflow_history {
            Some(Ok(history)) => match match structured_reservation.as_ref() {
                Some(structured) => history.reserve_v2(structured).await,
                None => history.reserve(&reservation).await,
            } {
                Ok(()) => (Some(history.clone()), None),
                Err(error)
                    if matches!(
                        error.reason,
                        bridge_core::workflow_history::LedgerUnavailableReason::Collision
                            | bridge_core::workflow_history::LedgerUnavailableReason::UnsupportedConfiguration
                    ) =>
                {
                    let _ = self
                        .task_store
                        .mark_attempt_telemetry_unavailable(
                            &task,
                            &identity.attempt_id,
                            error.reason,
                        )
                        .await;
                    let _ = self
                        .task_store
                        .set_terminal(
                            &task,
                            TaskRecordStatus::Interrupted,
                            None,
                            Some(if error.reason
                                == bridge_core::workflow_history::LedgerUnavailableReason::Collision
                            {
                                "attempt identity collision"
                            } else {
                                "unsupported history configuration"
                            }),
                            self.clock.now_ms(),
                        )
                        .await;
                    if let Some(context) = context.as_ref() {
                        self.workflow_runs.lock().await.remove(context);
                    }
                    return Err(BridgeError::DurableEvidenceUnavailable {
                        reason: error.reason.as_str(),
                    });
                }
                Err(error) => (None, Some(error.reason)),
            },
            Some(Err(reason)) => (None, Some(*reason)),
            None => (
                None,
                Some(bridge_core::workflow_history::LedgerUnavailableReason::Open),
            ),
        };
        let attempt_telemetry = AttemptTelemetryState::default();
        if let Some(reason) = telemetry_unavailable {
            attempt_telemetry.record(reason);
            self.observer.record_workflow(
                &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason },
            );
            tracing::warn!(
                reason = reason.as_str(),
                "workflow summary telemetry unavailable"
            );
            if let Err(error) = self
                .task_store
                .mark_attempt_telemetry_unavailable(&task, &identity.attempt_id, reason)
                .await
            {
                tracing::warn!(error = ?error, "workflow telemetry marker persistence failed");
            }
        }
        let locator = WorkflowLocator {
            task_id: task.clone(),
            execution_id: identity.execution_id.clone(),
            attempt_id: identity.attempt_id.clone(),
            attempt_ordinal: identity.ordinal,
            parent_attempt_id: identity.parent_attempt_id.clone(),
            telemetry_unavailable,
        };
        let hub = Arc::new(TaskProgressHub::new());
        self.progress_hubs
            .lock()
            .await
            .insert(task.clone(), hub.clone());
        self.workflow_cancels
            .lock()
            .await
            .insert(task.clone(), token.clone());
        // Preserve CancelTask's pre-admission latch. Once the task row exists,
        // later cancels address `workflow_cancels` directly; this closes the only
        // gap before that registration becomes visible.
        if self
            .session_store
            .cancel_requested(&task)
            .await
            .unwrap_or(false)
        {
            token.cancel();
        }
        let prompt_dispatch = history.as_ref().map(|history| {
            workflow_prompt_dispatch_barrier_with_state(
                history.clone(),
                self.task_store.clone(),
                task.clone(),
                identity.attempt_id.clone(),
                self.observer.clone(),
                attempt_telemetry.clone(),
            )
        });
        let terminal_barrier = workflow_terminal_summary_barrier(
            history,
            attempt_telemetry,
            self.task_store.clone(),
            task.clone(),
            identity.clone(),
            self.observer.clone(),
            wf_id.as_str().to_owned(),
            attempt_started,
            0,
        );
        let mut deps = self.detached_deps();
        if let (Some(authority), Some(admission), Some(_)) =
            (&admitted, &self.workflow_admission, &self.executor)
        {
            if authority
                .run_spec
                .fallback_chains
                .as_ref()
                .is_some_and(|chains| !chains.is_empty())
            {
                deps.executor = Some(Arc::new(
                    WorkflowExecutor::new(self.registry.clone()).with_local_fallback(
                        admission.clone(),
                        authority.clone(),
                        self.task_store.clone(),
                        task.clone(),
                    ),
                ));
            }
        }
        let run_context = WorkflowRunContext {
            session_cwd,
            task_id: Some(task.clone()),
            make_rich_sink: None,
            observer: self.observer.clone(),
            // A served workflow's heartbeat key is its task id (`TaskLiveness`).
            observer_key: Some(task.as_str().to_owned()),
            ..WorkflowRunContext::default()
        };
        let accounting = self.accounting.clone().map(|service| {
            bridge_workflow::accounting::WorkflowAccountingInvocationV1::new(
                service,
                identity.clone(),
                wf_id.clone(),
            )
        });
        let runner = spawn_detached_workflow_accounted(
            &deps,
            task.clone(),
            input,
            graph,
            identity.run_id().to_string(),
            token.clone(),
            HashMap::new(),
            run_context,
            hub,
            prompt_dispatch,
            Some(terminal_barrier),
            admitted,
            None,
            accounting,
        );
        if let Some(context) = context {
            let workflow_runs = self.workflow_runs.clone();
            tokio::spawn(async move {
                let _ = runner.await;
                // No successor can occupy this context before this removal: the
                // current entry remains the admission guard for the runner's
                // entire lifetime.
                workflow_runs.lock().await.remove(&context);
            });
        } else {
            // Dropping a Tokio JoinHandle detaches the durable runner.
            drop(runner);
        }

        Ok(locator)
    }

    /// Return one exact ledger attempt. This is the recovery/status authority for
    /// direct unary and MCP attempts that intentionally have no TaskRecord row.
    pub async fn attempt_status(
        &self,
        attempt: &bridge_core::ids::AttemptId,
    ) -> Result<bridge_core::workflow_history::AttemptRecord, BridgeError> {
        let history = match &self.workflow_history {
            Some(Ok(history)) => history,
            Some(Err(reason)) => {
                return Err(BridgeError::DurableEvidenceUnavailable {
                    reason: reason.as_str(),
                });
            }
            None => {
                return Err(BridgeError::DurableEvidenceUnavailable {
                    reason: bridge_core::workflow_history::LedgerUnavailableReason::Open.as_str(),
                });
            }
        };
        let row = history
            .attempt(attempt)
            .await
            .map_err(|error| BridgeError::DurableEvidenceUnavailable {
                reason: error.reason.as_str(),
            })?
            .ok_or(BridgeError::TaskNotFound)?;
        Ok(bridge_core::workflow_history::compatibility_project_attempt_record(row))
    }

    /// Return status for exactly one warm context or detached task.
    pub async fn status(
        &self,
        ctx: Option<ContextId>,
        task: Option<TaskId>,
    ) -> Result<StatusDto, BridgeError> {
        match (ctx, task) {
            (Some(_), Some(_)) => Err(BridgeError::InvalidRequest {
                field: "context|task_id (exactly one)",
            }),
            (None, None) => Err(BridgeError::InvalidRequest {
                field: "context|task_id (one required)",
            }),
            (Some(c), None) => {
                let info = self
                    .session_manager
                    .status(&c)
                    .await
                    .ok_or(BridgeError::SessionNotFound)?;
                Ok(StatusDto::Session(
                    self.session_status_dto(&c, &info).await?,
                ))
            }
            (None, Some(t)) => {
                let rec = self
                    .task_store
                    .get(&t)
                    .await?
                    .ok_or(BridgeError::TaskNotFound)?;
                Ok(StatusDto::Task(self.task_status_dto(&rec).await?))
            }
        }
    }

    async fn session_status_dto(
        &self,
        ctx: &ContextId,
        info: &crate::session_manager::SessionStatusInfo,
    ) -> Result<SessionStatusDto, BridgeError> {
        let mut dto = SessionStatusDto::from(info);
        if self.trace_refs_enabled {
            if let Some(row) = self.task_store.latest_turn_log_row_for_session(ctx).await? {
                dto.trace = Some(TraceRefs {
                    turn: Some(turn_ref(&row.turn_id)),
                    ..TraceRefs::default()
                });
            }
        }
        Ok(dto)
    }

    /// Enumerate all live warm sessions and expiring/cleanup-failed tombstones managed by the
    /// coordinator's [`SessionManager`].
    pub async fn list_sessions(&self) -> Vec<crate::session_manager::SessionSummaryInfo> {
        self.session_manager.list_sessions().await
    }

    async fn task_status_dto(&self, rec: &TaskRecord) -> Result<TaskStatusDto, BridgeError> {
        let mut dto = TaskStatusDto::from(rec);
        let evidence = self.task_store.workflow_task_evidence(&rec.id).await?;
        dto.workflow_outcome = evidence.workflow_outcome;
        dto.policy_trigger = evidence.policy_trigger_json;
        dto.nodes = self.task_store.node_terminal_evidence(&rec.id).await?;
        if let Some(locator) = self.task_store.get_attempt_locator(&rec.id).await? {
            dto.execution_id = Some(locator.identity.execution_id);
            dto.attempt_id = Some(locator.identity.attempt_id);
            dto.attempt_ordinal = Some(locator.identity.ordinal);
            dto.parent_attempt_id = locator.identity.parent_attempt_id;
            dto.telemetry_unavailable = locator.telemetry_unavailable;
        }

        if let Some(agg) = self.task_store.turn_log_usage_for_task(&rec.id).await? {
            let total_tokens = agg
                .total_tokens
                .unwrap_or_else(|| agg.input_tokens.unwrap_or(0) + agg.output_tokens.unwrap_or(0));
            dto.usage = Some(UsageSnapshot {
                used: None,
                size: None,
                cost: agg.cost,
                terminal: Some(TerminalUsage {
                    total_tokens,
                    input_tokens: agg.input_tokens,
                    output_tokens: agg.output_tokens,
                    thought_tokens: agg.thought_tokens,
                    cached_read_tokens: agg.cached_read_tokens,
                    cached_write_tokens: agg.cached_write_tokens,
                }),
                at_ms: if agg.at_ms == 0 {
                    rec.updated_ms
                } else {
                    agg.at_ms
                },
            });
        }

        if self.trace_refs_enabled {
            let turn_rows = self
                .task_store
                .turn_log_rows_for_task(&rec.id, self.max_task_turns)
                .await?;
            let turns = if turn_rows.is_empty() {
                None
            } else {
                Some(turn_rows.iter().map(|row| turn_ref(&row.turn_id)).collect())
            };

            let nodes = self.task_store.node_checkpoint_nodes(&rec.id).await?;
            let artifacts = if nodes.is_empty() {
                None
            } else {
                Some(
                    nodes
                        .iter()
                        .map(|node| (node.as_str().to_string(), artifact_ref(&rec.id, node)))
                        .collect::<BTreeMap<_, _>>(),
                )
            };

            dto.trace = Some(TraceRefs {
                turn: None,
                turns,
                journal: Some(journal_ref(&rec.id)),
                artifacts,
            });
        }

        Ok(dto)
    }

    /// Clear a warm context and its children, rejecting while a workflow run owns the
    /// context. `force = true` aborts an in-flight warm turn (fires its abort token)
    /// instead of rejecting; `false` is the non-force clear (rejects a running turn).
    pub async fn clear(
        &self,
        ctx: ContextId,
        force: bool,
    ) -> Result<crate::session_manager::ResetOutcome, BridgeError> {
        let runs = self.workflow_runs.lock().await;
        if runs.contains_key(&ctx) {
            return Err(BridgeError::HandleBusy);
        }
        let result = self.session_manager.clear_with_children(&ctx, force).await;
        drop(runs);
        result
    }

    /// Cancel a detached task live when possible, then durably flip Working -> Canceled.
    pub async fn cancel_task(&self, id: TaskId) -> Result<bool, BridgeError> {
        if let Some(tok) = self.workflow_cancels.lock().await.get(&id) {
            tok.cancel();
        }
        self.task_store
            .cancel_if_working(&id, self.clock.now_ms())
            .await
    }

    /// Wait up to `grace` for in-flight detached workflows to publish their terminal state and
    /// leave `workflow_cancels`. Returns immediately for a zero `grace`. Cancel-safe: dropping
    /// it (e.g. on a signal) leaves the runs untouched for [`Self::shutdown`].
    pub async fn drain_workflows(&self, grace: std::time::Duration) {
        if grace.is_zero() {
            return;
        }
        let _ = tokio::time::timeout(grace, async {
            while !self.workflow_cancels.lock().await.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await;
    }

    /// Shutdown hook for stdin EOF: cancel live detached work and release all warm sessions.
    pub async fn shutdown(&self) {
        let toks: Vec<(TaskId, CancellationToken)> = self
            .workflow_cancels
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (id, tok) in toks {
            tok.cancel();
            let _ = self
                .task_store
                .cancel_if_working(&id, self.clock.now_ms())
                .await;
        }
        self.session_manager.release_all().await;
    }

    /// Boot-time detached task resume.
    pub async fn resume(&self) -> Result<(), BridgeError> {
        self.resume_with_cap(self.resume_attempt_cap).await
    }

    /// Run the same attempt-first boot sequence with an explicit resume cap.
    /// Kept public for the legacy inbound test/operator adapter; production serve
    /// uses `resume()` and the configured cap.
    #[doc(hidden)]
    pub async fn resume_with_cap(&self, cap: u32) -> Result<(), BridgeError> {
        self.refuse_governed_unsupported_route()?;
        // Boot reconciliation interrupts active summaries. Never sweep a
        // successor launched by a previous boot pass on this same store.
        let boot = match self.task_store.recovery_fence() {
            Some(fence) => {
                let guard = fence.boot.lock().await;
                if *guard {
                    return Ok(());
                }
                Some(guard)
            }
            None => None,
        };
        // Hidden terminal rows from a prior crash must reconcile before any
        // checkpoint scan or conservative active-summary interruption.
        if !reconcile_pending_terminal_projections(&self.detached_deps()).await {
            tracing::warn!("pending terminal projection reconciliation incomplete; resume refused");
            return Err(BridgeError::StoreFailure);
        }
        if !reconcile_terminal_checkpoints(&self.detached_deps()).await {
            tracing::warn!("terminal-checkpoint attempt reconciliation incomplete; resume refused");
            return Err(BridgeError::StoreFailure);
        }
        if let Some(Ok(history)) = &self.workflow_history {
            let mut excluded = match self
                .task_store
                .terminal_attempts_with_telemetry_markers()
                .await
            {
                Ok(excluded) => excluded,
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "terminal telemetry-marker scan failed; resume refused"
                    );
                    return Err(BridgeError::StoreFailure);
                }
            };
            if let Some(fence) = self.task_store.recovery_fence() {
                excluded.extend(fence.claimed_attempts());
            }
            if let Err(error) = history
                .interrupt_active_excluding(self.clock.now_ms(), &excluded)
                .await
            {
                self.observer.record_workflow(
                    &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable {
                        reason: error.reason,
                    },
                );
                tracing::warn!(
                    reason = error.reason.as_str(),
                    "workflow history boot reconciliation unavailable; resume refused"
                );
                // Re-running a provider while its prior summary is still active
                // would create two live attempts. Leave primary tasks Working so
                // a later healthy boot can reconcile and resume safely.
                return Err(BridgeError::StoreFailure);
            }
        }
        // Release before dispatch: claims also take this lock. Subsequent
        // boot calls must not sweep history once dispatch can begin.
        if let Some(mut done) = boot {
            *done = true;
        }
        match self.batch_deps() {
            Some(bdeps) => {
                crate::batch::resume_all_with_accounting(&bdeps, cap, self.accounting.clone()).await
            }
            None => {
                resume_non_batch_tasks_with_accounting(
                    &self.detached_deps(),
                    cap,
                    self.accounting.clone(),
                )
                .await
            }
        }
        Ok(())
    }
}

/// Records telemetry on a dropped coordinator turn, while the nested shared completion guard owns the
/// exact finish/cancel/expire fallback. `collect_turn` settles synchronously on ordinary paths and then
/// disarms this wrapper; cancellation mid-drain drops the nested guard without retaining this telemetry
/// observer in any detached cleanup flight.
struct TurnFinishGuard {
    observer: Arc<dyn Observer>,
    ctx: TurnContext,
    started: Instant,
    armed: bool,
    usage: Arc<std::sync::Mutex<Option<UsageSnapshot>>>,
    completion: Option<WarmCompletionGuard>,
}

impl TurnFinishGuard {
    fn observe_exit(&mut self, exit: WarmCompletionExit<'_>) {
        if let Some(completion) = self.completion.as_mut() {
            completion.observe_exit(exit);
        }
    }

    async fn complete(
        &mut self,
    ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
        match self.completion.take() {
            Some(completion) => completion.complete().await,
            None => Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete),
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TurnFinishGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let ctx = self.ctx.clone();
        let observer = self.observer.clone();
        let started = self.started;
        observer.record(&ObsEvent::TurnFinished {
            ctx: &ctx,
            latency: started.elapsed(),
            ttft: None,
            outcome: &TurnOutcome::Canceled,
        });
        let usage = self.usage.lock().unwrap_or_else(|e| e.into_inner()).clone();
        observer.record(&ObsEvent::UsageFinalized {
            ctx: &ctx,
            usage: usage.as_ref(),
            fin: UsageFinalization::TurnFinal,
        });
        // Dropping the still-armed shared completion guard starts its exact
        // generation/operation-bound fallback without retaining this telemetry
        // observer in the detached cleanup task.
        drop(self.completion.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::session_manager::SessionManager;
    use async_trait::async_trait;
    use bridge_core::diagnostics::{
        DiagnosticFailureClass, DiagnosticPhase, DiagnosticRedactor, FailureDiagnostic,
        FailureDiagnosticInput, FailureDisposition,
    };
    use bridge_core::domain::{
        AgentEntry, AgentKind, Effort, Part, PeerTaskId, PendingRequest, PermissionDecision,
        PermissionRequest, RegistrySnapshot, SessionContext,
    };
    use bridge_core::error::BridgeError;
    use bridge_core::execution_policy::{
        FanOutPolicyV1, SynthesisModeV1, WorkflowControlDefaultsV1,
    };
    use bridge_core::ids::{AgentId, ContextId, NodeId, SessionId};
    use bridge_core::orch::{TerminalUsage, UsageCost, UsageSnapshot};
    use bridge_core::ports::{
        AgentBackend, BackendObservers, BackendStream, BoundEntryUseV1, DiagnosticObserver,
        EntryUseTokenV1, Lease, Resolved, TurnContext, TurnOutcome, Update,
    };
    use bridge_core::task_store::{
        MemoryTaskStore, TaskAttemptLocator, TaskRecord, TaskRecordStatus, TaskStore,
        TurnLogFinalized, TurnLogFinished, TurnUsageFinalization,
    };
    use bridge_core::workflow_history::{
        AttemptReservation, AttemptTerminal, CompletedAttempt, LedgerError,
        LedgerUnavailableReason, MemoryWorkflowHistoryStore, TerminalWrite, WorkflowHistoryStore,
    };
    use bridge_workflow::graph::WorkflowNode;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct NoopLease;
    impl Lease for NoopLease {}

    struct FakeBackend {
        prompt_gate: Option<Arc<Notify>>,
        prompt_calls: AtomicUsize,
        release_calls: AtomicUsize,
        release_disposition: StdMutex<bridge_core::ports::BackendCleanupDispositionV1>,
        flight_supported: std::sync::atomic::AtomicBool,
        fail_release: std::sync::atomic::AtomicBool,
        release_gate: Option<Arc<Notify>>,
        configured_turns: Arc<StdMutex<Vec<(SessionId, TurnMeta)>>>,
        terminal_evidence_capability: bridge_core::terminal_evidence::EvidenceCapability,
    }

    impl FakeBackend {
        fn new(prompt_gate: Option<Arc<Notify>>) -> Self {
            Self {
                prompt_gate,
                prompt_calls: AtomicUsize::new(0),
                release_calls: AtomicUsize::new(0),
                release_disposition: StdMutex::new(
                    bridge_core::ports::BackendCleanupDispositionV1::Complete,
                ),
                flight_supported: std::sync::atomic::AtomicBool::new(true),
                fail_release: std::sync::atomic::AtomicBool::new(false),
                release_gate: None,
                configured_turns: Arc::new(StdMutex::new(Vec::new())),
                terminal_evidence_capability:
                    bridge_core::terminal_evidence::EvidenceCapability::Unsupported,
            }
        }

        fn with_missing_v1_terminal_evidence() -> Self {
            let mut backend = Self::new(None);
            backend.terminal_evidence_capability =
                bridge_core::terminal_evidence::EvidenceCapability::V1;
            backend
        }

        fn with_blocked_release(release_gate: Arc<Notify>) -> Self {
            Self {
                prompt_gate: None,
                prompt_calls: AtomicUsize::new(0),
                release_calls: AtomicUsize::new(0),
                release_disposition: StdMutex::new(
                    bridge_core::ports::BackendCleanupDispositionV1::Complete,
                ),
                flight_supported: std::sync::atomic::AtomicBool::new(true),
                fail_release: std::sync::atomic::AtomicBool::new(false),
                release_gate: Some(release_gate),
                configured_turns: Arc::new(StdMutex::new(Vec::new())),
                terminal_evidence_capability:
                    bridge_core::terminal_evidence::EvidenceCapability::Unsupported,
            }
        }

        fn set_release_disposition(
            &self,
            disposition: bridge_core::ports::BackendCleanupDispositionV1,
        ) {
            *self.release_disposition.lock().unwrap() = disposition;
        }

        fn refuse_flight_exposure(&self) {
            self.flight_supported.store(false, AtomicOrdering::SeqCst);
        }
    }

    #[async_trait]
    impl AgentBackend for FakeBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.prompt_calls.fetch_add(1, AtomicOrdering::SeqCst);
            if let Some(gate) = &self.prompt_gate {
                gate.notified().await;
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

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        fn resource_flight_v1(
            &self,
        ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
            if self.flight_supported.load(AtomicOrdering::SeqCst) {
                Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
            } else {
                Err(BridgeError::ResourceFlightUnsupported)
            }
        }

        async fn release_session_checked(
            &self,
            _session: &SessionId,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.release_calls.fetch_add(1, AtomicOrdering::SeqCst);
            if let Some(gate) = &self.release_gate {
                gate.notified().await;
            }
            if self.fail_release.load(AtomicOrdering::SeqCst) {
                Err(BridgeError::StoreFailure)
            } else {
                Ok(*self.release_disposition.lock().unwrap())
            }
        }

        async fn configure_turn(&self, session: &SessionId, meta: TurnMeta) {
            self.configured_turns
                .lock()
                .unwrap()
                .push((session.clone(), meta));
        }

        fn terminal_evidence_capability(
            &self,
        ) -> bridge_core::terminal_evidence::EvidenceCapability {
            self.terminal_evidence_capability
        }
    }

    struct FakeRegistry {
        entry: AgentEntry,
        backend: Arc<dyn AgentBackend>,
        resolved: Arc<StdMutex<Vec<AgentId>>>,
    }

    #[async_trait]
    impl AgentRegistry for FakeRegistry {
        async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
            self.resolved.lock().unwrap().push(id.clone());
            if *id != self.entry.id {
                return Err(BridgeError::UnknownAgent {
                    id: id.as_str().into(),
                });
            }
            Ok(Resolved {
                entry: Arc::new(self.entry.clone()),
                backend: self.backend.clone(),
                lease: Box::new(NoopLease),
            })
        }

        fn bind_entry_use(&self, id: &AgentId) -> Option<BoundEntryUseV1> {
            if id != &self.entry.id {
                return None;
            }
            let entry = Arc::new(self.entry.clone());
            Some(BoundEntryUseV1 {
                use_token: EntryUseTokenV1::new(Arc::new(()), &entry, 1),
                entry,
                lease: Box::new(NoopLease),
            })
        }

        async fn resolve_bound(
            &self,
            bound: &BoundEntryUseV1,
            _effect: &bridge_core::execution_policy::BoundProviderEffectV1,
            _observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<Arc<dyn AgentBackend>, BridgeError> {
            if bound.entry.id != self.entry.id || !bound.use_token.matches_entry(&bound.entry) {
                return Err(BridgeError::ConfigMismatch {
                    field: "bound_entry",
                });
            }
            Ok(self.backend.clone())
        }

        fn default_id(&self) -> AgentId {
            self.entry.id.clone()
        }
        fn configured_effective(
            &self,
            id: &AgentId,
        ) -> Option<bridge_core::domain::EffectiveConfig> {
            (*id == self.entry.id).then(|| bridge_core::domain::effective_config(&self.entry, None))
        }

        async fn apply(&self, _snapshot: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        fn entry_snapshot(&self, id: &AgentId) -> Option<Arc<AgentEntry>> {
            (*id == self.entry.id).then(|| Arc::new(self.entry.clone()))
        }

        fn list(&self) -> Vec<AgentId> {
            vec![self.entry.id.clone()]
        }
    }

    struct NoEffectRegistry {
        default_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AgentRegistry for NoEffectRegistry {
        async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
            panic!("colliding direct admission must not resolve the registry")
        }

        fn default_id(&self) -> AgentId {
            self.default_calls.fetch_add(1, AtomicOrdering::SeqCst);
            AgentId::parse("codex").unwrap()
        }

        fn configured_effective(
            &self,
            _id: &AgentId,
        ) -> Option<bridge_core::domain::EffectiveConfig> {
            None
        }

        async fn apply(&self, _snapshot: RegistrySnapshot) -> Result<(), BridgeError> {
            Ok(())
        }

        fn list(&self) -> Vec<AgentId> {
            vec![AgentId::parse("codex").unwrap()]
        }
    }

    struct ScriptedBackend {
        text: String,
        usage: Option<UsageSnapshot>,
        prompts: StdMutex<Vec<(SessionId, Vec<Part>)>>,
    }

    impl ScriptedBackend {
        fn new(text: &str) -> Self {
            Self {
                text: text.into(),
                usage: None,
                prompts: StdMutex::new(Vec::new()),
            }
        }

        fn with_usage(text: &str, usage: UsageSnapshot) -> Self {
            Self {
                text: text.into(),
                usage: Some(usage),
                prompts: StdMutex::new(Vec::new()),
            }
        }

        fn prompt_sessions(&self) -> Vec<SessionId> {
            self.prompts
                .lock()
                .unwrap()
                .iter()
                .map(|(session, _)| session.clone())
                .collect()
        }
    }

    #[async_trait]
    impl AgentBackend for ScriptedBackend {
        async fn prompt(
            &self,
            session: &SessionId,
            parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            self.prompts.lock().unwrap().push((session.clone(), parts));
            let mut updates = vec![Ok(Update::Text(self.text.clone()))];
            if let Some(usage) = &self.usage {
                updates.push(Ok(Update::Usage(usage.clone())));
            }
            updates.push(Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }));
            Ok(Box::pin(tokio_stream::iter(updates)))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    /// Emits each string as a separate `Update::Text` delta, then Done. This models a
    /// streaming agent; the translator accumulates these deltas into the final Artifact.
    struct DeltaBackend {
        deltas: Vec<String>,
    }

    #[async_trait]
    impl AgentBackend for DeltaBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let mut updates: Vec<Result<Update, BridgeError>> = self
                .deltas
                .iter()
                .map(|d| Ok(Update::Text(d.clone())))
                .collect();
            updates.push(Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }));
            Ok(Box::pin(tokio_stream::iter(updates)))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct ProgressEvidenceBackend {
        deltas: Vec<String>,
        replay_last_advance: bool,
    }

    #[async_trait]
    impl AgentBackend for ProgressEvidenceBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            panic!("coordinator must use prompt_with_observers")
        }

        async fn prompt_with_observers(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
            observers: BackendObservers,
        ) -> Result<BackendStream, BridgeError> {
            let mut advance = 0_u64;
            let _ = observers.activity.record(
                bridge_core::attempt_activity::AttemptPhase::Provider,
                bridge_core::attempt_activity::ActivityReason::MessageDelta,
                advance,
            );
            for delta in &self.deltas {
                advance = advance
                    .saturating_add(u64::try_from(delta.chars().count()).unwrap_or(u64::MAX));
                let _ = observers.activity.record(
                    bridge_core::attempt_activity::AttemptPhase::Provider,
                    bridge_core::attempt_activity::ActivityReason::MessageDelta,
                    advance,
                );
            }
            if self.replay_last_advance {
                let _ = observers.activity.record(
                    bridge_core::attempt_activity::AttemptPhase::Provider,
                    bridge_core::attempt_activity::ActivityReason::MessageDelta,
                    advance,
                );
            }

            let mut updates: Vec<Result<Update, BridgeError>> = self
                .deltas
                .iter()
                .cloned()
                .map(Update::Text)
                .map(Ok)
                .collect();
            updates.push(Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }));
            Ok(Box::pin(tokio_stream::iter(updates)))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    /// Emits text deltas without a terminal Done. The translator flushes these as Status
    /// events only, so coordinator text collection must fall back when no Artifact exists.
    struct NoDoneBackend {
        deltas: Vec<String>,
    }

    #[async_trait]
    impl AgentBackend for NoDoneBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let updates: Vec<Result<Update, BridgeError>> = self
                .deltas
                .iter()
                .map(|d| Ok(Update::Text(d.clone())))
                .collect();
            Ok(Box::pin(tokio_stream::iter(updates)))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    /// Panics if `prompt` is ever called — proves the pre-first-poll abort never reaches `backend.prompt`.
    struct PanicOnPromptBackend;

    #[async_trait]
    impl AgentBackend for PanicOnPromptBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            panic!("backend.prompt must not be called when the turn was aborted pre-first-poll");
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct ErrorBackend {
        error: BridgeError,
        releases: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AgentBackend for ErrorBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            Ok(Box::pin(tokio_stream::iter(vec![Err(self.error.clone())])))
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

        fn resource_flight_v1(
            &self,
        ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
            Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
        }

        async fn release_session_checked(
            &self,
            _session: &SessionId,
        ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
            self.releases.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete)
        }
    }

    fn structured_agent_failure(class: DiagnosticFailureClass) -> BridgeError {
        BridgeError::agent_failure(
            FailureDiagnostic::build_static_code(
                FailureDiagnosticInput {
                    failed_phase: DiagnosticPhase::PromptStream,
                    last_completed_phase: Some(DiagnosticPhase::PromptStart),
                    class,
                    disposition: FailureDisposition::Fatal,
                    code: "ignored".to_owned(),
                    summary: "bounded test failure".to_owned(),
                    causes: Vec::new(),
                    stderr_observed: false,
                    stderr_line_count: 0,
                    stderr_scope: None,
                    stderr_tail: None,
                    stderr_redaction: None,
                    retry_after_ms: None,
                    reset_at_ms: None,
                    prompt_may_have_been_accepted: true,
                },
                "test.warm.failure",
                &DiagnosticRedactor::default(),
            )
            .unwrap(),
        )
    }

    #[derive(Default)]
    struct FakeSessionStore {
        sessions: StdMutex<HashMap<String, SessionId>>,
        pending: StdMutex<HashMap<String, PendingRequest>>,
        peers: StdMutex<HashMap<String, PeerTaskId>>,
        cancels: StdMutex<std::collections::HashSet<String>>,
        fanouts: StdMutex<std::collections::HashSet<String>>,
    }

    #[async_trait]
    impl SessionStore for FakeSessionStore {
        async fn put(&self, task: &TaskId, session: &SessionId) -> Result<(), BridgeError> {
            self.sessions
                .lock()
                .unwrap()
                .insert(task.as_str().into(), session.clone());
            Ok(())
        }

        async fn session_for(&self, task: &TaskId) -> Result<Option<SessionId>, BridgeError> {
            Ok(self.sessions.lock().unwrap().get(task.as_str()).cloned())
        }

        async fn put_pending(
            &self,
            task: &TaskId,
            req: &PendingRequest,
        ) -> Result<(), BridgeError> {
            self.pending
                .lock()
                .unwrap()
                .insert(task.as_str().into(), req.clone());
            Ok(())
        }

        async fn take_pending(&self, task: &TaskId) -> Result<Option<PendingRequest>, BridgeError> {
            Ok(self.pending.lock().unwrap().remove(task.as_str()))
        }

        async fn set_peer_task(&self, task: &TaskId, peer: &PeerTaskId) -> Result<(), BridgeError> {
            self.peers
                .lock()
                .unwrap()
                .insert(task.as_str().into(), peer.clone());
            Ok(())
        }

        async fn peer_task_for(&self, task: &TaskId) -> Result<Option<PeerTaskId>, BridgeError> {
            Ok(self.peers.lock().unwrap().get(task.as_str()).cloned())
        }

        async fn request_cancel(&self, task: &TaskId) -> Result<(), BridgeError> {
            self.cancels.lock().unwrap().insert(task.as_str().into());
            Ok(())
        }

        async fn cancel_requested(&self, task: &TaskId) -> Result<bool, BridgeError> {
            Ok(self.cancels.lock().unwrap().contains(task.as_str()))
        }

        async fn set_fanout(&self, task: &TaskId) -> Result<(), BridgeError> {
            self.fanouts.lock().unwrap().insert(task.as_str().into());
            Ok(())
        }

        async fn is_fanout(&self, task: &TaskId) -> Result<bool, BridgeError> {
            Ok(self.fanouts.lock().unwrap().contains(task.as_str()))
        }
    }

    #[derive(Default)]
    struct ReconciliationFailureHistory {
        inner: MemoryWorkflowHistoryStore,
    }

    #[async_trait]
    impl WorkflowHistoryStore for ReconciliationFailureHistory {
        async fn reserve(&self, row: &AttemptReservation) -> Result<(), LedgerError> {
            self.inner.reserve(row).await
        }

        async fn mark_prompt_acceptance(
            &self,
            id: &bridge_core::ids::AttemptId,
            acceptance: &str,
        ) -> Result<(), LedgerError> {
            self.inner.mark_prompt_acceptance(id, acceptance).await
        }

        async fn terminalize(
            &self,
            id: &bridge_core::ids::AttemptId,
            terminal: &AttemptTerminal,
        ) -> Result<TerminalWrite, LedgerError> {
            self.inner.terminalize(id, terminal).await
        }
        async fn set_pinned(
            &self,
            id: &bridge_core::ids::AttemptId,
            pinned: bool,
        ) -> Result<bool, LedgerError> {
            self.inner.set_pinned(id, pinned).await
        }

        async fn interrupt_active(&self, _completed_ms: i64) -> Result<u64, LedgerError> {
            Err(LedgerError::new(LedgerUnavailableReason::Io))
        }

        async fn latest_reservation_for_task(
            &self,
            task: &TaskId,
        ) -> Result<Option<AttemptReservation>, LedgerError> {
            self.inner.latest_reservation_for_task(task).await
        }

        async fn completed_between(
            &self,
            start_ms: i64,
            end_ms: i64,
        ) -> Result<Vec<CompletedAttempt>, LedgerError> {
            self.inner.completed_between(start_ms, end_ms).await
        }
    }

    #[derive(Default)]
    struct UnsupportedStructuredAdmissionHistory {
        inner: MemoryWorkflowHistoryStore,
    }

    #[async_trait]
    impl WorkflowHistoryStore for UnsupportedStructuredAdmissionHistory {
        async fn reserve(&self, row: &AttemptReservation) -> Result<(), LedgerError> {
            self.inner.reserve(row).await
        }

        async fn reserve_v2(
            &self,
            _row: &bridge_core::workflow_history::AttemptReservationV2,
        ) -> Result<(), LedgerError> {
            Err(LedgerError::new(
                LedgerUnavailableReason::UnsupportedConfiguration,
            ))
        }

        async fn mark_prompt_acceptance(
            &self,
            id: &bridge_core::ids::AttemptId,
            acceptance: &str,
        ) -> Result<(), LedgerError> {
            self.inner.mark_prompt_acceptance(id, acceptance).await
        }

        async fn terminalize(
            &self,
            id: &bridge_core::ids::AttemptId,
            terminal: &AttemptTerminal,
        ) -> Result<TerminalWrite, LedgerError> {
            self.inner.terminalize(id, terminal).await
        }

        async fn set_pinned(
            &self,
            id: &bridge_core::ids::AttemptId,
            pinned: bool,
        ) -> Result<bool, LedgerError> {
            self.inner.set_pinned(id, pinned).await
        }

        async fn interrupt_active(&self, completed_ms: i64) -> Result<u64, LedgerError> {
            self.inner.interrupt_active(completed_ms).await
        }

        async fn latest_reservation_for_task(
            &self,
            task: &TaskId,
        ) -> Result<Option<AttemptReservation>, LedgerError> {
            self.inner.latest_reservation_for_task(task).await
        }

        async fn completed_between(
            &self,
            start_ms: i64,
            end_ms: i64,
        ) -> Result<Vec<CompletedAttempt>, LedgerError> {
            self.inner.completed_between(start_ms, end_ms).await
        }
    }

    #[derive(Default)]
    struct PromptBarrierFailureHistory {
        inner: MemoryWorkflowHistoryStore,
        fail_terminal: std::sync::atomic::AtomicBool,
        conflict_terminal: std::sync::atomic::AtomicBool,
        commit_then_fail_terminal_once: std::sync::atomic::AtomicBool,
        mark_calls: AtomicUsize,
        terminal_calls: AtomicUsize,
    }

    #[derive(Default)]
    struct WorkflowBalanceObserver {
        started: AtomicUsize,
        finished: AtomicUsize,
        stopped: AtomicUsize,
        unavailable: AtomicUsize,
    }

    impl Observer for WorkflowBalanceObserver {
        fn record(&self, _event: &bridge_core::ports::ObsEvent<'_>) {}

        fn record_workflow(&self, event: &bridge_core::ports::WorkflowObsEvent<'_>) {
            match event {
                bridge_core::ports::WorkflowObsEvent::Started { .. } => {
                    self.started.fetch_add(1, AtomicOrdering::SeqCst);
                }
                bridge_core::ports::WorkflowObsEvent::Finished { .. } => {
                    self.finished.fetch_add(1, AtomicOrdering::SeqCst);
                }
                bridge_core::ports::WorkflowObsEvent::Stopped { .. } => {
                    self.stopped.fetch_add(1, AtomicOrdering::SeqCst);
                }
                bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { .. } => {
                    self.unavailable.fetch_add(1, AtomicOrdering::SeqCst);
                }
            }
        }
    }

    #[async_trait]
    impl WorkflowHistoryStore for PromptBarrierFailureHistory {
        async fn reserve(&self, row: &AttemptReservation) -> Result<(), LedgerError> {
            self.inner.reserve(row).await
        }

        async fn mark_prompt_acceptance(
            &self,
            _id: &bridge_core::ids::AttemptId,
            _acceptance: &str,
        ) -> Result<(), LedgerError> {
            self.mark_calls.fetch_add(1, AtomicOrdering::SeqCst);
            Err(LedgerError::new(LedgerUnavailableReason::Io))
        }

        async fn terminalize(
            &self,
            id: &bridge_core::ids::AttemptId,
            terminal: &AttemptTerminal,
        ) -> Result<TerminalWrite, LedgerError> {
            self.terminal_calls.fetch_add(1, AtomicOrdering::SeqCst);
            if self.conflict_terminal.load(AtomicOrdering::SeqCst) {
                return Ok(TerminalWrite::Conflict);
            }
            if self
                .commit_then_fail_terminal_once
                .swap(false, AtomicOrdering::SeqCst)
            {
                self.inner.terminalize(id, terminal).await?;
                return Err(LedgerError::new(LedgerUnavailableReason::Io));
            }
            if self.fail_terminal.load(AtomicOrdering::SeqCst) {
                Err(LedgerError::new(LedgerUnavailableReason::Io))
            } else {
                self.inner.terminalize(id, terminal).await
            }
        }
        async fn set_pinned(
            &self,
            id: &bridge_core::ids::AttemptId,
            pinned: bool,
        ) -> Result<bool, LedgerError> {
            self.inner.set_pinned(id, pinned).await
        }

        async fn interrupt_active(&self, completed_ms: i64) -> Result<u64, LedgerError> {
            self.inner.interrupt_active(completed_ms).await
        }

        async fn interrupt_active_excluding(
            &self,
            completed_ms: i64,
            excluded: &[bridge_core::ids::AttemptId],
        ) -> Result<u64, LedgerError> {
            self.inner
                .interrupt_active_excluding(completed_ms, excluded)
                .await
        }

        async fn latest_reservation_for_task(
            &self,
            task: &TaskId,
        ) -> Result<Option<AttemptReservation>, LedgerError> {
            self.inner.latest_reservation_for_task(task).await
        }

        async fn completed_between(
            &self,
            start_ms: i64,
            end_ms: i64,
        ) -> Result<Vec<CompletedAttempt>, LedgerError> {
            self.inner.completed_between(start_ms, end_ms).await
        }
    }

    #[tokio::test]
    async fn successful_real_mcp_attempt_row_is_timing_incomplete_and_not_calibration_eligible() {
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let backend = Arc::new(FakeBackend::new(None));
        let observer = Arc::new(WorkflowBalanceObserver::default());
        let fixture = coordinator_fixture_with_backend_and_observer(
            Arc::new(HashMap::new()),
            backend,
            observer,
        );
        let coordinator = fixture
            .coordinator
            .with_workflow_history(Ok(history.clone()));
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let attempt_id = identity.attempt_id.clone();

        let output = coordinator
            .prompt_with_identity(prompt_params("hi"), identity)
            .await
            .unwrap();
        assert_eq!(output.stop_reason, "completed");

        let row = history
            .attempt(&attempt_id)
            .await
            .unwrap()
            .expect("real MCP attempt row exists");
        assert_eq!(
            row.reservation.surface,
            bridge_core::workflow_history::ExecutionSurface::Mcp
        );
        let terminal = row.terminal.expect("real MCP attempt terminalized");
        assert_eq!(terminal.work_ms, 0);
        assert!(terminal.phase_durations.is_empty());
        assert!(!terminal.telemetry_complete);

        let completed = history.completed_between(0, i64::MAX).await.unwrap();
        let report = bridge_core::workflow_history::report(0, i64::MAX, &completed);
        assert_eq!(report.sample_count, 1);
        assert_eq!(report.calibration_sample_count, 0);
        assert_eq!(report.excluded.get("telemetry_incomplete"), Some(&1));
    }

    #[tokio::test]
    async fn public_exact_recovery_projects_legacy_rows_from_custom_history_stores() {
        for surface in [
            bridge_core::workflow_history::ExecutionSurface::DirectUnary,
            bridge_core::workflow_history::ExecutionSurface::Mcp,
        ] {
            let history = Arc::new(MemoryWorkflowHistoryStore::new());
            let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
            let reservation = AttemptReservation {
                identity: identity.clone(),
                task_id: Some(
                    bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap(),
                ),
                workflow: "direct".into(),
                task_class: "direct".into(),
                surface,
                policy: "r2f0a".into(),
                workload_fingerprint: "legacy-direct".into(),
                started_ms: 1_000,
                workload_fingerprint_complete: true,
                prompt_acceptance: "not_dispatched".into(),
                pinned: false,
            };
            history.reserve(&reservation).await.unwrap();
            let legacy = AttemptTerminal {
                completed_ms: 2_000,
                work_ms: 1_000,
                end_to_end_ms: 1_000,
                queue_ms: 0,
                cancellation_ms: 0,
                cleanup_ms: 0,
                finalization_ms: 0,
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
                prompt_acceptance: "not_dispatched".into(),
                cleanup_disposition: "complete".into(),
                node_counts: bridge_core::workflow_history::NodeCounts::default(),
                policy_trigger_json: None,
                phase_durations: vec![bridge_core::workflow_history::PhaseDuration {
                    phase: "work".into(),
                    duration_ms: 1_000,
                }],
                telemetry_complete: true,
                monotonic_clock: true,
            };
            history
                .terminalize(&identity.attempt_id, &legacy)
                .await
                .unwrap();
            assert!(
                history
                    .attempt(&identity.attempt_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .terminal
                    .unwrap()
                    .telemetry_complete,
                "the custom store deliberately returns the unprojected legacy row"
            );

            let coordinator = coordinator_fixture(Arc::new(HashMap::new()))
                .coordinator
                .with_workflow_history(Ok(history));
            let recovered = coordinator
                .attempt_status(&identity.attempt_id)
                .await
                .unwrap();
            let terminal = recovered.terminal.unwrap();
            assert_eq!(terminal.end_to_end_ms, 1_000);
            assert_eq!(terminal.work_ms, 0);
            assert!(terminal.phase_durations.is_empty());
            assert!(!terminal.telemetry_complete);
        }
    }

    #[tokio::test]
    async fn actual_prompt_barrier_failure_cleans_up_then_terminalizes_once() {
        for (fail_release, fail_terminal, expected_cleanup) in [
            (false, false, "complete"),
            (true, false, "failed"),
            (false, true, "none"),
        ] {
            let history = Arc::new(PromptBarrierFailureHistory::default());
            history
                .fail_terminal
                .store(fail_terminal, AtomicOrdering::SeqCst);
            let backend = Arc::new(FakeBackend::new(None));
            backend
                .fail_release
                .store(fail_release, AtomicOrdering::SeqCst);
            let observer = Arc::new(WorkflowBalanceObserver::default());
            let fixture = coordinator_fixture_with_backend_and_observer(
                Arc::new(HashMap::new()),
                backend.clone(),
                observer.clone(),
            );
            let coordinator = fixture
                .coordinator
                .with_workflow_history(Ok(history.clone()));
            let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();

            let error = match coordinator
                .prompt_with_identity(prompt_params("hi"), identity)
                .await
            {
                Ok(_) => panic!("prompt barrier failure unexpectedly succeeded"),
                Err(error) => error,
            };
            assert!(matches!(
                error,
                BridgeError::DurableEvidenceUnavailable { reason: "io" }
            ));
            assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);
            assert_eq!(backend.release_calls.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(history.mark_calls.load(AtomicOrdering::SeqCst), 1);
            let expected_terminal_calls = if fail_terminal { 2 } else { 1 };
            tokio::time::timeout(Duration::from_secs(1), async {
                while history.terminal_calls.load(AtomicOrdering::SeqCst) < expected_terminal_calls
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("caller Drop must settle its one asynchronous terminal retry");
            assert_eq!(
                history.terminal_calls.load(AtomicOrdering::SeqCst),
                expected_terminal_calls
            );
            assert_eq!(observer.started.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(
                observer.finished.load(AtomicOrdering::SeqCst)
                    + observer.stopped.load(AtomicOrdering::SeqCst),
                1
            );

            let rows = history.completed_between(0, i64::MAX).await.unwrap();
            if fail_terminal {
                assert!(rows.is_empty());
                assert_eq!(observer.stopped.load(AtomicOrdering::SeqCst), 1);
            } else {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].terminal.outcome, "failed");
                assert_eq!(rows[0].terminal.terminal_reason, "prompt_barrier_failed");
                assert_eq!(rows[0].terminal.prompt_acceptance, "unknown");
                assert_eq!(rows[0].terminal.cleanup_disposition, expected_cleanup);
            }
        }
    }

    #[tokio::test]
    async fn preparation_failures_preserve_original_and_settlement_outcomes() {
        for fail_settlement in [false, true] {
            for selection_mismatch in [false, true] {
                let store = Arc::new(OneShotPendingTaskStore::with_faults(false, false, false));
                store
                    .fail_usage_settlement
                    .store(fail_settlement, AtomicOrdering::SeqCst);
                let backend = Arc::new(FakeBackend::new(None));
                let fixture =
                    coordinator_fixture_with_backend(Arc::new(HashMap::new()), backend.clone());
                let coordinator = fixture
                    .coordinator
                    .with_accounting(bridge_core::accounting::AccountingV1::new(store.clone()))
                    .with_workflow_history(Ok(Arc::new(PromptBarrierFailureHistory::default())));
                let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
                let failure = if selection_mismatch {
                    let usage = coordinator
                        .prepare_usage(
                            identity,
                            &AgentId::parse("codex").unwrap(),
                            None,
                            None,
                            "direct",
                            None,
                        )
                        .await
                        .unwrap();
                    let translator = Translator::for_turn(backend.clone(), usage);
                    let session = SessionId::parse("mismatch").unwrap();
                    let context = TurnContext {
                        turn_id: Coordinator::new_turn_id().unwrap(),
                        session_id: ctx("mismatch"),
                        task_id: None,
                        agent: "codex".into(),
                        model: Some("different-model".into()),
                        effort: None,
                        mode: None,
                        workflow: None,
                        node: None,
                        attempt: 0,
                        prompt_id: None,
                        traceparent: None,
                    };
                    let failure = translator
                        .run_observed(
                            backend.as_ref(),
                            coordinator.session_store.as_ref(),
                            coordinator.policy.as_ref(),
                            &TaskId::parse("mismatch").unwrap(),
                            &session,
                            vec![],
                            direct_diagnostic_observer(),
                            context,
                            Arc::new(bridge_core::harvest::NoopHarvestAuditStore),
                        )
                        .next()
                        .await
                        .unwrap()
                        .unwrap_err();
                    failure
                } else {
                    match coordinator
                        .prompt_with_identity_outcome(prompt_params("hi"), identity)
                        .await
                    {
                        Ok(_) => panic!("barrier must refuse dispatch"),
                        Err(failure) => failure,
                    }
                };
                let original = if selection_mismatch {
                    BridgeError::ConfigMismatch {
                        field: "accounting selection",
                    }
                } else {
                    BridgeError::DurableEvidenceUnavailable { reason: "io" }
                };
                assert_eq!(failure.original, original);
                assert_eq!(
                    failure.persistence,
                    fail_settlement.then_some(BridgeError::StoreFailure)
                );
                assert_eq!(store.usage_settlements.load(AtomicOrdering::SeqCst), 1);
                assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);
            }
        }
    }

    async fn prompt_barrier_failure_terminal(
        backend: Arc<FakeBackend>,
    ) -> bridge_core::workflow_history::AttemptTerminal {
        let history = Arc::new(PromptBarrierFailureHistory::default());
        let fixture = coordinator_fixture_with_backend_and_observer(
            Arc::new(HashMap::new()),
            backend,
            Arc::new(WorkflowBalanceObserver::default()),
        );
        let coordinator = fixture
            .coordinator
            .with_workflow_history(Ok(history.clone()));
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        match coordinator
            .prompt_with_identity(prompt_params("hi"), identity)
            .await
        {
            Ok(_) => panic!("prompt barrier failure unexpectedly succeeded"),
            Err(BridgeError::DurableEvidenceUnavailable { reason: "io" }) => {}
            Err(error) => panic!("unexpected prompt error: {error:?}"),
        }
        history
            .completed_between(0, i64::MAX)
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("one terminal row")
            .terminal
    }

    #[tokio::test]
    async fn detached_cleanup_projects_each_protective_disposition_exactly() {
        for (disposition, expected) in [
            (
                bridge_core::ports::BackendCleanupDispositionV1::Retained,
                "retained",
            ),
            (
                bridge_core::ports::BackendCleanupDispositionV1::Preserved,
                "preserved",
            ),
            (
                bridge_core::ports::BackendCleanupDispositionV1::Unknown,
                "unknown",
            ),
        ] {
            let backend = Arc::new(FakeBackend::new(None));
            backend.set_release_disposition(disposition);
            let terminal = prompt_barrier_failure_terminal(backend.clone()).await;
            assert_eq!(terminal.cleanup_disposition, expected);
            assert_eq!(backend.release_calls.load(AtomicOrdering::SeqCst), 1);
        }
    }

    async fn detached_cleanup_settles_protective_disposition_in_both_stores(
        disposition: bridge_core::ports::BackendCleanupDispositionV1,
        expected: &'static str,
    ) {
        let stores: [(&str, Arc<dyn WorkflowHistoryStore>); 2] = [
            (
                "memory",
                Arc::new(MemoryWorkflowHistoryStore::new()) as Arc<dyn WorkflowHistoryStore>,
            ),
            (
                "sqlite",
                Arc::new(bridge_store::sqlite::SqliteStore::open_in_memory().unwrap())
                    as Arc<dyn WorkflowHistoryStore>,
            ),
        ];

        let mut settlement_failures = Vec::new();
        for (store_name, history) in stores {
            let backend = Arc::new(FakeBackend::new(None));
            backend.set_release_disposition(disposition);
            let fixture = coordinator_fixture_with_backend_and_observer(
                Arc::new(HashMap::new()),
                backend.clone(),
                Arc::new(NoopObserver),
            );
            let coordinator = fixture
                .coordinator
                .with_workflow_history(Ok(history.clone()));
            let context = ctx(&format!("ctx-detached-{expected}-{store_name}"));
            let turn = coordinator
                .session_manager
                .checkout_turn(
                    &context,
                    AgentId::parse("codex").unwrap(),
                    None,
                    Some(SessionCwd::parse("/tmp/repo").unwrap()),
                )
                .await
                .unwrap();
            let mut completion = WarmCompletionGuard::finish_owner(
                coordinator.session_manager.clone(),
                context,
                turn.generation,
                turn.op,
                turn.expiry_intent,
                Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
            );
            let failure = structured_agent_failure(DiagnosticFailureClass::Transport);
            completion.observe_exit(WarmCompletionExit::Error(&failure));
            let cleanup = completion.transfer_cleanup_custody().await;

            let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
            let attempt_id = identity.attempt_id.clone();
            let mut attempt = coordinator
                .admit_direct_attempt(
                    identity,
                    bridge_core::workflow_history::ExecutionSurface::DirectUnary,
                    "direct",
                    format!("detached-{expected}-{store_name}"),
                    true,
                )
                .await
                .unwrap();
            attempt
                .finish_with_detached_cleanup("failed", "prompt_failed", true, cleanup)
                .await
                .unwrap();

            let settled = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let terminal = history
                        .attempt(&attempt_id)
                        .await
                        .unwrap()
                        .and_then(|row| row.terminal)
                        .expect("detached cleanup writes the initial terminal");
                    if terminal.cleanup_disposition != "pending" {
                        break terminal;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let Ok(terminal) = settled else {
                settlement_failures.push(store_name);
                continue;
            };
            assert_eq!(terminal.cleanup_disposition, expected, "{store_name}");
            assert_eq!(backend.release_calls.load(AtomicOrdering::SeqCst), 1);

            for invalid in ["pending", "garbage"] {
                let error = history
                    .settle_cleanup(&attempt_id, invalid)
                    .await
                    .expect_err("invalid cleanup settlement vocabulary must be rejected");
                assert_eq!(
                    error.reason,
                    LedgerUnavailableReason::Schema,
                    "{store_name}: {invalid}"
                );
            }
            assert_eq!(
                history
                    .settle_cleanup(&attempt_id, "complete")
                    .await
                    .unwrap(),
                TerminalWrite::Conflict,
                "{store_name} must reject a conflicting second settlement"
            );
        }
        assert!(
            settlement_failures.is_empty(),
            "detached cleanup did not settle {expected} durably in {settlement_failures:?}"
        );
    }

    #[tokio::test]
    async fn detached_retained_cleanup_settles_durably_in_both_stores() {
        detached_cleanup_settles_protective_disposition_in_both_stores(
            bridge_core::ports::BackendCleanupDispositionV1::Retained,
            "retained",
        )
        .await;
    }

    #[tokio::test]
    async fn detached_preserved_cleanup_settles_durably_in_both_stores() {
        detached_cleanup_settles_protective_disposition_in_both_stores(
            bridge_core::ports::BackendCleanupDispositionV1::Preserved,
            "preserved",
        )
        .await;
    }

    #[tokio::test]
    async fn detached_unknown_cleanup_settles_durably_in_both_stores() {
        detached_cleanup_settles_protective_disposition_in_both_stores(
            bridge_core::ports::BackendCleanupDispositionV1::Unknown,
            "unknown",
        )
        .await;
    }

    #[tokio::test]
    async fn detached_cleanup_refuses_before_signaling_an_unexposed_backend() {
        let backend = Arc::new(FakeBackend::new(None));
        backend.refuse_flight_exposure();
        let terminal = prompt_barrier_failure_terminal(backend.clone()).await;

        assert_eq!(terminal.cleanup_disposition, "failed");
        assert_eq!(backend.release_calls.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn canceled_real_mcp_prompt_uses_unknown_cleanup_and_one_drop_terminal() {
        let history = Arc::new(PromptBarrierFailureHistory::default());
        let release_gate = Arc::new(Notify::new());
        let backend = Arc::new(FakeBackend::with_blocked_release(release_gate.clone()));
        let observer = Arc::new(WorkflowBalanceObserver::default());
        let fixture = coordinator_fixture_with_backend_and_observer(
            Arc::new(HashMap::new()),
            backend.clone(),
            observer.clone(),
        );
        let coordinator = Arc::new(
            fixture
                .coordinator
                .with_workflow_history(Ok(history.clone())),
        );
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let attempt_id = identity.attempt_id.clone();

        let caller = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .prompt_with_identity(prompt_params("hi"), identity)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while backend.release_calls.load(AtomicOrdering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the real Coordinator caller must enter cleanup after the barrier failure");

        caller.abort();
        let join_error = match caller.await {
            Ok(_) => panic!("aborted Coordinator caller unexpectedly completed"),
            Err(error) => error,
        };
        assert!(join_error.is_cancelled());
        release_gate.notify_one();

        let terminal = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let rows = history.completed_between(0, i64::MAX).await.unwrap();
                if let Some(row) = rows.into_iter().next() {
                    break row.terminal;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("DirectAttemptHandle Drop must asynchronously terminalize the canceled caller");

        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(backend.release_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(history.mark_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(history.terminal_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(terminal.terminal_reason, "prompt_barrier_failed");
        assert_eq!(terminal.prompt_acceptance, "unknown");
        assert_eq!(terminal.cleanup_disposition, "unknown");
        assert!(terminal.degraded);
        assert!(!terminal.telemetry_complete);
        assert_eq!(observer.started.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(observer.finished.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(observer.stopped.load(AtomicOrdering::SeqCst), 1);

        let exact = history.inner.attempt(&attempt_id).await.unwrap().unwrap();
        assert_eq!(exact.terminal, Some(terminal));
    }

    #[tokio::test]
    async fn real_mcp_caller_drop_replays_ambiguous_terminal_exactly_once() {
        let history = Arc::new(PromptBarrierFailureHistory::default());
        history
            .commit_then_fail_terminal_once
            .store(true, AtomicOrdering::SeqCst);
        let backend = Arc::new(FakeBackend::new(None));
        let observer = Arc::new(WorkflowBalanceObserver::default());
        let fixture = coordinator_fixture_with_backend_and_observer(
            Arc::new(HashMap::new()),
            backend.clone(),
            observer.clone(),
        );
        let coordinator = fixture
            .coordinator
            .with_workflow_history(Ok(history.clone()));
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let attempt_id = identity.attempt_id.clone();

        let error = match coordinator
            .prompt_with_identity(prompt_params("hi"), identity)
            .await
        {
            Ok(_) => panic!("prompt barrier failure unexpectedly succeeded"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            BridgeError::DurableEvidenceUnavailable { reason: "io" }
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while history.terminal_calls.load(AtomicOrdering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the real caller's Drop path must retry the prepared terminal");

        let rows = history.completed_between(0, i64::MAX).await.unwrap();
        assert_eq!(rows.len(), 1, "the replay cannot create a second summary");
        let terminal = &rows[0].terminal;
        assert_eq!(terminal.terminal_reason, "prompt_barrier_failed");
        assert_eq!(terminal.prompt_acceptance, "unknown");
        assert_eq!(terminal.cleanup_disposition, "complete");
        assert!(terminal.degraded);
        assert!(!terminal.telemetry_complete);
        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(backend.release_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(history.mark_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(history.terminal_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(observer.started.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(observer.finished.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(observer.stopped.load(AtomicOrdering::SeqCst), 1);

        let exact = history.inner.attempt(&attempt_id).await.unwrap().unwrap();
        assert_eq!(exact.terminal.as_ref(), Some(terminal));
    }

    #[tokio::test]
    async fn terminal_summary_conflict_balances_direct_in_flight_once() {
        let history = Arc::new(PromptBarrierFailureHistory::default());
        history
            .conflict_terminal
            .store(true, AtomicOrdering::SeqCst);
        let observer = Arc::new(WorkflowBalanceObserver::default());
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let mut handle = admit_direct_attempt_with_history(
            Ok(history),
            observer.clone(),
            identity,
            bridge_core::workflow_history::ExecutionSurface::DirectUnary,
            "direct",
            "direct",
            bridge_core::workflow_history::fingerprint_workload_shape(b"conflict"),
            true,
            1,
            "caller_aborted",
        )
        .await
        .unwrap();

        assert!(matches!(
            handle
                .finish("failed", "prompt_failed", true, "not_needed")
                .await,
            Err(BridgeError::DurableEvidenceUnavailable {
                reason: "collision"
            })
        ));
        assert_eq!(observer.started.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(observer.finished.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(observer.stopped.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(observer.unavailable.load(AtomicOrdering::SeqCst), 1);

        drop(handle);
        assert_eq!(
            observer.stopped.load(AtomicOrdering::SeqCst),
            1,
            "Drop must not emit a second completion event"
        );
    }

    #[tokio::test]
    async fn shared_direct_admission_records_explicit_smoke_surface() {
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let attempt_id = identity.attempt_id.clone();
        let execution_id = identity.execution_id.clone();
        let mut handle = admit_direct_attempt_with_history(
            Ok(history.clone()),
            Arc::new(NoopObserver),
            identity,
            bridge_core::workflow_history::ExecutionSurface::Smoke,
            "smoke",
            "direct",
            "fixed_pong".into(),
            false,
            1,
            "smoke_aborted",
        )
        .await
        .unwrap();

        handle.mark_prompt_dispatch().await.unwrap();
        handle
            .finish_with_completeness("completed", "completed", false, "complete", false)
            .await
            .unwrap();

        let row = history.attempt(&attempt_id).await.unwrap().unwrap();
        assert_eq!(row.reservation.workflow, "smoke");
        assert_eq!(
            row.reservation.surface,
            bridge_core::workflow_history::ExecutionSurface::Smoke
        );
        assert_eq!(
            row.reservation.task_id.as_ref().map(TaskId::as_str),
            Some(execution_id.as_str())
        );
        let terminal = row.terminal.unwrap();
        assert_eq!(terminal.prompt_acceptance, "dispatch_uncertain");
        assert!(!terminal.telemetry_complete);
    }

    #[tokio::test]
    async fn resolved_v1_failure_controls_public_mcp_stop_reason() {
        let backend = Arc::new(FakeBackend::with_missing_v1_terminal_evidence());
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let coordinator = coordinator_fixture_with_backend(Arc::new(HashMap::new()), backend)
            .coordinator
            .with_workflow_history(Ok(history.clone()));
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let attempt_id = identity.attempt_id.clone();

        let output = coordinator
            .prompt_with_identity(prompt_params("hi"), identity)
            .await
            .expect("the resolved protocol failure remains a collected direct result");

        assert_eq!(output.text, "ok");
        assert_eq!(
            output.stop_reason, "protocol_terminal_evidence_missing",
            "the MCP projection must not retain the legacy completed stop reason"
        );
        let terminal = history
            .attempt(&attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .unwrap();
        assert_eq!(terminal.outcome, "failed");
        assert_eq!(
            terminal.terminal_reason,
            "protocol_terminal_evidence_missing"
        );
    }

    #[tokio::test]
    async fn direct_collision_refuses_before_default_registry_lookup() {
        let default_calls = Arc::new(AtomicUsize::new(0));
        let registry: Arc<dyn AgentRegistry> = Arc::new(NoEffectRegistry {
            default_calls: default_calls.clone(),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let coordinator = coordinator_fixture_with_registry(registry, clock)
            .with_workflow_history(Ok(history.clone()));
        let baseline_calls = default_calls.load(AtomicOrdering::SeqCst);
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        history
            .reserve(&AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task),
                workflow: "direct".into(),
                task_class: "direct".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::Mcp,
                policy: "r2f0a".into(),
                workload_fingerprint: "existing".into(),
                started_ms: 1,
                workload_fingerprint_complete: false,
                prompt_acceptance: "not_dispatched".into(),
                pinned: false,
            })
            .await
            .unwrap();
        let params = OpParams {
            workflow: None,
            skill: None,
            input: "hello".into(),
            context: None,
            fork_from: None,
            handoff_from: None,
            agent: None,
            model: None,
            effort: None,
            mode: None,
            cwd: Some("/tmp/repo".into()),
        };

        let error = coordinator
            .prompt_with_identity(params, identity)
            .await
            .err()
            .expect("the duplicate locator must refuse");
        assert!(matches!(
            error,
            BridgeError::DurableEvidenceUnavailable {
                reason: "collision"
            }
        ));
        assert_eq!(
            default_calls.load(AtomicOrdering::SeqCst),
            baseline_calls,
            "identity collision must refuse before the registry default is read"
        );
    }

    struct AllowPolicy;

    impl PolicyEngine for AllowPolicy {
        fn decide(
            &self,
            _req: &PermissionRequest,
            _ctx: &SessionContext,
        ) -> Result<PermissionDecision, BridgeError> {
            Ok(PermissionDecision::Approve)
        }
    }

    fn entry() -> AgentEntry {
        AgentEntry {
            id: AgentId::parse("codex").unwrap(),
            cmd: Some("codex".into()),
            base_url: None,
            api_key_env: None,
            args: Vec::new(),
            kind: AgentKind::Acp,
            model_provider: None,
            model: None,
            effort: Some(Effort::High),
            mode: None,
            preflight: false,
            fallback_models: vec![],
            cwd: None,
            session_cwd: None,
            sandbox: None,
            watchdog: None,
            liveness: None,
            mcp: Vec::new(),
            mcp_delivery: Default::default(),
            auth_method: None,
            pre_authenticated: false,
            host_fallback_eligible: false,
            rename_new_sessions: false,
            name: None,
            description: None,
            tags: Vec::new(),
            version: None,
            extensions: Default::default(),
        }
    }

    #[test]
    fn coordinator_constructs_with_full_state() {
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend: Arc::new(FakeBackend::new(None)),
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let session_manager = Arc::new(SessionManager::new_with_clock(
            registry.clone(),
            Duration::from_secs(60),
            clock.clone(),
        ));
        let task_store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let session_store: Arc<dyn SessionStore> = Arc::new(FakeSessionStore::default());
        let policy: Arc<dyn PolicyEngine> = Arc::new(AllowPolicy);

        let coordinator = Coordinator::new(
            session_manager.clone(),
            None,
            Arc::new(HashMap::new()),
            task_store,
            session_store,
            policy,
            registry,
            clock,
            Some(SessionCwd::parse("/tmp").unwrap()),
            None,
            Arc::new(NoopObserver),
            3,
        );

        assert!(Arc::ptr_eq(&coordinator.session_manager, &session_manager));
    }

    fn workflow(id: &str) -> Arc<WorkflowGraph> {
        Arc::new(WorkflowGraph {
            id: WorkflowId::parse(id).unwrap(),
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
        })
    }

    fn ctx(id: &str) -> ContextId {
        ContextId::parse(id).unwrap()
    }

    fn task(id: &str) -> TaskId {
        TaskId::parse(id).unwrap()
    }

    fn working_record(id: TaskId) -> TaskRecord {
        TaskRecord {
            id,
            workflow: "code-review".into(),
            status: TaskRecordStatus::Working,
            result: None,
            error: None,
            created_ms: 10,
            updated_ms: 10,
            last_artifact_ms: None,
            input: "input".into(),
            workflow_spec_json: None,
            resume_attempts: 0,
            session_cwd: None,
            batch_id: None,
            item_id: None,
            artifacts_purged_at: None,
        }
    }

    struct Fixture {
        coordinator: Coordinator,
        task_store: Arc<MemoryTaskStore>,
    }

    /// Delegating primary store with one-shot faults around the recovered
    /// terminal projection transaction and its exact post-write read.
    struct OneShotPendingTaskStore {
        inner: MemoryTaskStore,
        fail_pending_once: std::sync::atomic::AtomicBool,
        fail_after_pending_once: std::sync::atomic::AtomicBool,
        fail_pending_read_once: std::sync::atomic::AtomicBool,
        fail_scan_once: std::sync::atomic::AtomicBool,
        fail_usage_settlement: std::sync::atomic::AtomicBool,
        usage_settlements: AtomicUsize,
    }

    impl OneShotPendingTaskStore {
        fn new() -> Self {
            Self::with_faults(true, false, false)
        }

        fn ambiguous_commit() -> Self {
            Self::with_faults(false, true, false)
        }

        fn post_commit_read_failure() -> Self {
            Self::with_faults(false, false, true)
        }

        fn with_faults(
            fail_pending_once: bool,
            fail_after_pending_once: bool,
            fail_pending_read_once: bool,
        ) -> Self {
            Self {
                inner: MemoryTaskStore::new(),
                fail_pending_once: std::sync::atomic::AtomicBool::new(fail_pending_once),
                fail_after_pending_once: std::sync::atomic::AtomicBool::new(
                    fail_after_pending_once,
                ),
                fail_pending_read_once: std::sync::atomic::AtomicBool::new(fail_pending_read_once),
                fail_scan_once: std::sync::atomic::AtomicBool::new(false),
                fail_usage_settlement: std::sync::atomic::AtomicBool::new(false),
                usage_settlements: AtomicUsize::new(0),
            }
        }

        fn fail_next_scan(&self) {
            self.fail_scan_once
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl bridge_core::harvest::HarvestAuditStore for OneShotPendingTaskStore {
        fn retains_audit_records(&self) -> bool {
            bridge_core::harvest::HarvestAuditStore::retains_audit_records(&self.inner)
        }

        async fn commit_bundle(
            &self,
            raw: bridge_core::harvest::HarvestRawRecordV1,
            decision: bridge_core::harvest::HarvestSanitizationDecisionV1,
        ) -> Result<
            bridge_core::harvest::HarvestAuditCommit,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            bridge_core::harvest::HarvestAuditStore::commit_bundle(&self.inner, raw, decision).await
        }

        async fn get_by_audit_id(
            &self,
            audit_id: &str,
        ) -> Result<
            Option<bridge_core::harvest::HarvestAuditBundleV1>,
            bridge_core::harvest::HarvestAuditStoreError,
        > {
            bridge_core::harvest::HarvestAuditStore::get_by_audit_id(&self.inner, audit_id).await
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
            bridge_core::harvest::HarvestAuditStore::get_by_attempt_key(
                &self.inner,
                run_id,
                node_id,
                attempt_id,
                turn_id,
            )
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
            bridge_core::harvest::HarvestAuditStore::list_by_task_id(
                &self.inner,
                task_id,
                after_audit_id,
                limit,
            )
            .await
        }
    }

    #[async_trait]
    impl TaskStore for OneShotPendingTaskStore {
        async fn start_usage_attempt_v1(
            &self,
            _: &bridge_core::accounting::UsageAttemptV1,
        ) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn update_usage_attempt_v1(
            &self,
            _: &str,
            dispatched: bool,
            _: Option<UsageSnapshot>,
            finalized: bool,
        ) -> Result<(), BridgeError> {
            assert!(
                !dispatched && finalized,
                "only preparation settlement is expected"
            );
            self.usage_settlements.fetch_add(1, AtomicOrdering::SeqCst);
            if self.fail_usage_settlement.load(AtomicOrdering::SeqCst) {
                Err(BridgeError::StoreFailure)
            } else {
                Ok(())
            }
        }

        async fn create(&self, rec: &TaskRecord) -> Result<(), BridgeError> {
            self.inner.create(rec).await
        }

        async fn create_with_attempt_locator(
            &self,
            rec: &TaskRecord,
            locator: &TaskAttemptLocator,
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
            reason: LedgerUnavailableReason,
        ) -> Result<(), BridgeError> {
            self.inner
                .mark_attempt_telemetry_unavailable(task, attempt, reason)
                .await
        }

        async fn get_attempt_locator(
            &self,
            task: &TaskId,
        ) -> Result<Option<TaskAttemptLocator>, BridgeError> {
            self.inner.get_attempt_locator(task).await
        }

        async fn terminal_attempts_with_telemetry_markers(
            &self,
        ) -> Result<Vec<bridge_core::ids::AttemptId>, BridgeError> {
            self.inner.terminal_attempts_with_telemetry_markers().await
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
        ) -> Result<
            Vec<(
                NodeId,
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
            operation_id: &bridge_core::ids::OperationId,
            ts: i64,
        ) -> Result<i64, BridgeError> {
            self.inner
                .record_node_started(task, node, operation_id, ts)
                .await
        }

        #[allow(clippy::too_many_arguments)]
        async fn put_node_checkpoint_sequenced(
            &self,
            task: &TaskId,
            node: &NodeId,
            operation_id: &bridge_core::ids::OperationId,
            output: &str,
            ok: bool,
            ts: i64,
            usage: Option<&bridge_core::orch::UsageSnapshot>,
        ) -> Result<i64, BridgeError> {
            self.inner
                .put_node_checkpoint_sequenced(task, node, operation_id, output, ok, ts, usage)
                .await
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

        #[allow(clippy::too_many_arguments)]
        async fn set_terminal_sequenced_pending(
            &self,
            task: &TaskId,
            operation_id: &bridge_core::ids::OperationId,
            status: TaskRecordStatus,
            result: Option<&str>,
            error: Option<&str>,
            ts: i64,
            attempt_id: &bridge_core::ids::AttemptId,
            terminal: &AttemptTerminal,
        ) -> Result<i64, BridgeError> {
            if self
                .fail_pending_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(BridgeError::StoreFailure);
            }
            let committed = self
                .inner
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
                .await;
            if committed.is_ok()
                && self
                    .fail_after_pending_once
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(BridgeError::StoreFailure);
            }
            committed
        }

        async fn pending_terminal_projection(
            &self,
            task: &TaskId,
        ) -> Result<Option<bridge_core::task_store::PendingTerminalProjection>, BridgeError>
        {
            if self
                .fail_pending_read_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(BridgeError::StoreFailure);
            }
            self.inner.pending_terminal_projection(task).await
        }

        async fn pending_terminal_projections(
            &self,
        ) -> Result<Vec<bridge_core::task_store::PendingTerminalProjection>, BridgeError> {
            if self
                .fail_scan_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(BridgeError::StoreFailure);
            }
            self.inner.pending_terminal_projections().await
        }

        async fn mark_terminal_projection_ready(
            &self,
            task: &TaskId,
            attempt_id: &bridge_core::ids::AttemptId,
        ) -> Result<(), BridgeError> {
            self.inner
                .mark_terminal_projection_ready(task, attempt_id)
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
    fn coordinator_fixture(workflows: Arc<HashMap<WorkflowId, Arc<WorkflowGraph>>>) -> Fixture {
        coordinator_fixture_with_backend(workflows, Arc::new(FakeBackend::new(None)))
    }

    fn coordinator_fixture_with_backend(
        workflows: Arc<HashMap<WorkflowId, Arc<WorkflowGraph>>>,
        backend: Arc<FakeBackend>,
    ) -> Fixture {
        coordinator_fixture_with_backend_and_observer(workflows, backend, Arc::new(NoopObserver))
    }

    fn coordinator_fixture_with_backend_and_observer(
        workflows: Arc<HashMap<WorkflowId, Arc<WorkflowGraph>>>,
        backend: Arc<FakeBackend>,
        observer: Arc<dyn Observer>,
    ) -> Fixture {
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend,
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let session_manager = Arc::new(SessionManager::new_with_clock(
            registry.clone(),
            Duration::from_secs(60),
            clock.clone(),
        ));
        let task_store = Arc::new(MemoryTaskStore::new());
        let task_store_dyn: Arc<dyn TaskStore> = task_store.clone();
        let session_store: Arc<dyn SessionStore> = Arc::new(FakeSessionStore::default());
        let policy: Arc<dyn PolicyEngine> = Arc::new(AllowPolicy);
        let executor = Arc::new(WorkflowExecutor::new(registry.clone()));
        let coordinator = Coordinator::new(
            session_manager,
            Some(executor),
            workflows,
            task_store_dyn,
            session_store,
            policy,
            registry,
            clock,
            Some(SessionCwd::parse("/tmp").unwrap()),
            None,
            observer,
            3,
        );
        Fixture {
            coordinator,
            task_store,
        }
    }

    fn workflow_params() -> OpParams {
        OpParams {
            workflow: Some("code-review".into()),
            skill: None,
            input: typed_code_review_input().into(),
            context: None,
            fork_from: None,
            handoff_from: None,
            agent: None,
            model: None,
            effort: None,
            mode: None,
            cwd: Some("/tmp/repo".into()),
        }
    }

    fn typed_code_review_input() -> &'static str {
        "---\ntask-type: code-review\n---\n# Review task\n\n## Description\nReview the change.\n\n## Acceptance Criteria\n- Report findings\n"
    }

    fn prompt_params(input: &str) -> OpParams {
        OpParams {
            workflow: None,
            skill: None,
            input: input.into(),
            context: None,
            fork_from: None,
            handoff_from: None,
            agent: Some(AgentId::parse("codex").unwrap()),
            model: None,
            effort: None,
            mode: None,
            cwd: Some("/tmp/repo".into()),
        }
    }

    fn coordinator_fixture_with_registry(
        registry: Arc<dyn AgentRegistry>,
        clock: Arc<dyn Clock>,
    ) -> Coordinator {
        let session_manager = Arc::new(SessionManager::new_with_clock(
            registry.clone(),
            Duration::from_secs(60),
            clock.clone(),
        ));
        let task_store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
        let session_store: Arc<dyn SessionStore> = Arc::new(FakeSessionStore::default());
        let policy: Arc<dyn PolicyEngine> = Arc::new(AllowPolicy);
        Coordinator::new(
            session_manager,
            None,
            Arc::new(HashMap::new()),
            task_store,
            session_store,
            policy,
            registry,
            clock,
            Some(SessionCwd::parse("/tmp").unwrap()),
            None,
            Arc::new(NoopObserver),
            3,
        )
    }

    #[derive(Default)]
    struct ObserverPathBackend {
        prompts: StdMutex<Vec<Arc<dyn DiagnosticObserver>>>,
    }

    #[async_trait]
    impl AgentBackend for ObserverPathBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            panic!("coordinator must use the composite prompt path")
        }

        async fn prompt_with_observers(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
            observers: BackendObservers,
        ) -> Result<BackendStream, BridgeError> {
            assert!(observers.rich.is_none());
            self.prompts.lock().unwrap().push(observers.diagnostic);
            Ok(Box::pin(tokio_stream::iter(vec![Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            })])))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    struct ObserverPathRegistry {
        backend: Arc<ObserverPathBackend>,
        resolutions: StdMutex<Vec<Arc<dyn DiagnosticObserver>>>,
    }

    #[async_trait]
    impl AgentRegistry for ObserverPathRegistry {
        async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
            panic!("coordinator checkout must use observed resolution")
        }

        async fn resolve_observed(
            &self,
            id: &AgentId,
            observer: Arc<dyn DiagnosticObserver>,
        ) -> Result<Resolved, BridgeError> {
            self.resolutions.lock().unwrap().push(observer);
            Ok(Resolved {
                entry: Arc::new({
                    let mut entry = entry();
                    entry.id = id.clone();
                    entry
                }),
                backend: self.backend.clone(),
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
            vec![self.default_id()]
        }
    }

    #[tokio::test]
    async fn prompt_and_continue_thread_one_fresh_operation_observer() {
        let backend = Arc::new(ObserverPathBackend::default());
        let registry = Arc::new(ObserverPathRegistry {
            backend: backend.clone(),
            resolutions: StdMutex::new(Vec::new()),
        });
        let coordinator = coordinator_fixture_with_registry(
            registry.clone(),
            Arc::new(ManualClock::new(1_700_000_000_000)),
        );

        let first = coordinator.prompt(prompt_params("first")).await.unwrap();
        let first_resolution = registry.resolutions.lock().unwrap()[0].clone();
        let first_prompt = backend.prompts.lock().unwrap()[0].clone();
        assert!(
            Arc::ptr_eq(&first_resolution, &first_prompt),
            "prompt must use the checkout observer for collection"
        );

        let mut continuation = prompt_params("second");
        continuation.context = Some(first.context);
        let _ = coordinator.continue_turn(continuation).await.unwrap();

        let resolutions = registry.resolutions.lock().unwrap();
        let prompts = backend.prompts.lock().unwrap();
        assert_eq!(resolutions.len(), 1, "warm continue must not re-resolve");
        assert_eq!(prompts.len(), 2);
        assert!(
            !Arc::ptr_eq(&prompts[0], &prompts[1]),
            "each coordinator operation owns a fresh observer"
        );
    }

    #[tokio::test]
    async fn prompt_warm_returns_text_and_context() {
        let backend = Arc::new(ScriptedBackend::with_usage(
            "backend text",
            UsageSnapshot {
                used: Some(7),
                size: Some(10),
                cost: None,
                terminal: None,
                at_ms: 0,
            },
        ));
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend: backend.clone(),
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let coordinator = coordinator_fixture_with_registry(registry, clock);

        let out = coordinator.prompt(prompt_params("hello")).await.unwrap();

        assert_eq!(out.text, "backend text");
        assert_eq!(out.stop_reason, "completed");
        assert!(!out.context.as_str().is_empty());
        let status = coordinator
            .session_manager
            .status(&out.context)
            .await
            .unwrap();
        assert_eq!(status.usage.used, Some(7));
        assert_eq!(status.usage.at_ms, 1_700_000_000_000);
    }

    fn perm_key(ctx: &str, request_id: &str) -> bridge_core::permission::PermKey {
        bridge_core::permission::PermKey {
            context_id: ContextId::parse(ctx).unwrap(),
            generation: 3,
            op: OperationId::parse("turn-3").unwrap(),
            request_id: request_id.into(),
        }
    }

    fn pending_view(request_id: &str) -> bridge_core::permission::PendingPermissionView {
        bridge_core::permission::PendingPermissionView {
            request_id: request_id.into(),
            tool_call_id: "tool-1".into(),
            generation: 3,
            op: OperationId::parse("turn-3").unwrap(),
            title: "write file".into(),
            options: Vec::new(),
            raw_input: None,
            timeout_ms: 120_000,
        }
    }

    fn permit_params(
        ctx: &str,
        request_id: &str,
        decision: bridge_core::domain::PermitDecision,
    ) -> crate::params::PermitParams {
        crate::params::PermitParams {
            context: ContextId::parse(ctx).unwrap(),
            generation: 3,
            op: OperationId::parse("turn-3").unwrap(),
            request_id: request_id.into(),
            decision,
        }
    }

    #[tokio::test]
    async fn apply_permit_escalate_does_not_resolve() {
        let reg = bridge_core::permission::PermissionRegistry::new();
        let ctx = ContextId::parse("ctx-escalate").unwrap();
        let key = perm_key("ctx-escalate", "req-escalate");
        let (mut rx, _guard) = reg.register(key, pending_view("req-escalate"));

        let resolved = apply_permit(
            &reg,
            &permit_params(
                "ctx-escalate",
                "req-escalate",
                bridge_core::domain::PermitDecision::Escalate {
                    reason: Some("human".into()),
                },
            ),
        );

        assert!(!resolved);
        assert_eq!(reg.pending(&ctx).len(), 1);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn apply_permit_approve_resolves() {
        let reg = bridge_core::permission::PermissionRegistry::new();
        let key = perm_key("ctx-approve", "req-approve");
        let (rx, _guard) = reg.register(key, pending_view("req-approve"));

        let resolved = apply_permit(
            &reg,
            &permit_params(
                "ctx-approve",
                "req-approve",
                bridge_core::domain::PermitDecision::Approve {
                    option_id: Some("approved".into()),
                },
            ),
        );

        assert!(resolved);
        match rx.await.unwrap() {
            bridge_core::permission::PermissionResolution::Decided(
                bridge_core::domain::PermitDecision::Approve { option_id },
            ) => assert_eq!(option_id.as_deref(), Some("approved")),
            other => panic!("unexpected permission resolution: {other:?}"),
        }
    }

    #[test]
    fn apply_permit_unknown_request_false() {
        let reg = bridge_core::permission::PermissionRegistry::new();
        let resolved = apply_permit(
            &reg,
            &permit_params(
                "ctx-missing",
                "missing",
                bridge_core::domain::PermitDecision::Approve { option_id: None },
            ),
        );

        assert!(!resolved);
    }

    #[tokio::test]
    async fn prompt_default_agent_when_unset() {
        let backend = Arc::new(ScriptedBackend::new("default text"));
        let resolved = Arc::new(StdMutex::new(Vec::new()));
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend,
            resolved: resolved.clone(),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let coordinator = coordinator_fixture_with_registry(registry, clock);
        let mut p = prompt_params("hello");
        p.agent = None;

        let out = coordinator.prompt(p).await.unwrap();

        assert_eq!(out.text, "default text");
        assert_eq!(
            resolved.lock().unwrap().as_slice(),
            &[AgentId::parse("codex").unwrap()]
        );
    }

    #[tokio::test]
    async fn prompt_returns_full_text_from_streamed_chunks() {
        // s8 T10 live-gate: a delta-streaming agent (Text "OAK","LE","AF") must yield the FULL reply,
        // NOT the last delta. The translator's terminal Artifact carries the full text, which
        // `collect_turn` consumes directly.
        let backend = Arc::new(DeltaBackend {
            deltas: vec!["OAK".into(), "LE".into(), "AF".into()],
        });
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend,
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let coordinator = coordinator_fixture_with_registry(registry, clock);

        let out = coordinator.prompt(prompt_params("hi")).await.unwrap();
        assert_eq!(out.text, "OAKLEAF");

        // Same contract at translator chunk-cap scale (max_chunk = 1200): a single
        // large delta spanning multiple Status chunks must still surface as one
        // FULL Artifact text from Coordinator::prompt, not a truncated value.
        let expected_large = "z".repeat(3_001);
        let large_backend = Arc::new(DeltaBackend {
            deltas: vec![expected_large.clone()],
        });
        let large_registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend: large_backend,
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let large_coordinator = coordinator_fixture_with_registry(large_registry, clock);

        let out = large_coordinator.prompt(prompt_params("hi")).await.unwrap();
        assert_eq!(out.text, expected_large);
    }

    #[tokio::test]
    async fn r2f0b_real_coordinator_counts_only_genuine_provider_message_deltas() {
        for (deltas, replay_last_advance, expected_progress) in [
            (Vec::<String>::new(), false, 2),
            (vec!["first".to_owned(), String::new()], true, 3),
            (
                vec!["first".to_owned(), String::new(), "second".to_owned()],
                true,
                4,
            ),
        ] {
            let history = Arc::new(MemoryWorkflowHistoryStore::new());
            let backend: Arc<dyn AgentBackend> = Arc::new(ProgressEvidenceBackend {
                deltas,
                replay_last_advance,
            });
            let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
                entry: entry(),
                backend,
                resolved: Arc::new(StdMutex::new(Vec::new())),
            });
            let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
            let coordinator = coordinator_fixture_with_registry(registry, clock)
                .with_workflow_history(Ok(history.clone()));
            let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
            let attempt_id = identity.attempt_id.clone();

            coordinator
                .prompt_with_identity(prompt_params("private progress prompt"), identity)
                .await
                .unwrap();

            let tally = history
                .activity_tally(&attempt_id)
                .await
                .unwrap()
                .expect("real coordinator activity persisted");
            assert_eq!(
                tally.meaningful_progress, expected_progress,
                "synthetic artifact, empty delta, or replay advanced progress"
            );
            assert!(!serde_json::to_string(&tally)
                .unwrap()
                .contains("private progress prompt"));
        }
    }

    #[tokio::test]
    async fn prompt_rejects_stream_eof_without_done() {
        let backend = Arc::new(NoDoneBackend {
            deltas: vec!["OAK".into(), "LEAF".into()],
        });
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend,
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let coordinator = coordinator_fixture_with_registry(registry, clock);

        assert!(matches!(
            coordinator.prompt(prompt_params("hi")).await,
            Err(BridgeError::MissingTerminal)
        ));
    }

    #[tokio::test]
    async fn continue_reuses_the_same_warm_context() {
        let backend = Arc::new(ScriptedBackend::new("remembered codeword"));
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend: backend.clone(),
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let coordinator = coordinator_fixture_with_registry(registry, clock);

        let first = coordinator.prompt(prompt_params("first")).await.unwrap();
        let mut next = prompt_params("second");
        next.context = Some(first.context.clone());
        let second = coordinator.continue_turn(next).await.unwrap();

        assert_eq!(second.context, first.context);
        assert_eq!(second.text, "remembered codeword");
        let sessions = backend.prompt_sessions();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0], sessions[1]);
    }

    #[tokio::test]
    async fn continue_without_context_is_invalid() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));

        assert!(matches!(
            fixture
                .coordinator
                .continue_turn(prompt_params("hello"))
                .await,
            Err(BridgeError::InvalidRequest { field: "context" })
        ));
    }

    #[tokio::test]
    async fn continue_inherits_stored_cwd_fingerprint() {
        // s8 T10 review BLOCKER: a context minted by `run` WITH a cwd must be continuable with the
        // advertised `{input, context, model?, effort?}` shape. `continue` omits cwd/agent/overrides, so it must reuse
        // the context's STORED fingerprint — NOT re-derive (cwd=None) and trip `ConfigMismatch{cwd}`.
        let backend = Arc::new(ScriptedBackend::new("continued"));
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend: backend.clone(),
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let coordinator = coordinator_fixture_with_registry(registry, clock);

        // `run` with a cwd (prompt_params sets cwd = /tmp/repo, agent = codex).
        let first = coordinator.prompt(prompt_params("first")).await.unwrap();

        // `continue` with ONLY context + input — no cwd, no agent, no overrides.
        let cont = OpParams {
            workflow: None,
            skill: None,
            input: "second".into(),
            context: Some(first.context.clone()),
            fork_from: None,
            handoff_from: None,
            agent: None,
            model: None,
            effort: None,
            mode: None,
            cwd: None,
        };
        let second = coordinator.continue_turn(cont).await.unwrap();
        assert_eq!(second.context, first.context);
        assert_eq!(second.text, "continued");
    }

    #[tokio::test]
    async fn continue_unknown_context_is_session_not_found() {
        // `continue` must NOT mint a fresh session for an unknown context (that is `run`'s job).
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let cont = OpParams {
            workflow: None,
            skill: None,
            input: "x".into(),
            context: Some(ctx("ctx-nope")),
            fork_from: None,
            handoff_from: None,
            agent: None,
            model: None,
            effort: None,
            mode: None,
            cwd: None,
        };
        assert!(matches!(
            fixture.coordinator.continue_turn(cont).await,
            Err(BridgeError::SessionNotFound)
        ));
    }

    #[tokio::test]
    async fn collect_turn_pre_cancelled_abort_never_prompts() {
        // cancel-tokens F2 / L1: when the abort token is ALREADY cancelled at collect_turn's first poll,
        // the biased select takes the abort arm → events.next() is never polled → backend.prompt never
        // runs (the no-re-mint proof). PanicOnPromptBackend panics if prompt is called; reaching the
        // assertion proves it was not. The turn surfaces as "cancelled".
        let coordinator = coordinator_fixture(Arc::new(HashMap::new())).coordinator;
        let abort = CancellationToken::new();
        abort.cancel();
        let turn = crate::session_manager::WarmTurn {
            backend: Arc::new(PanicOnPromptBackend) as Arc<dyn AgentBackend>,
            session: SessionId::parse("ctx-abort-g1").unwrap(),
            usage_warning: None,
            generation: bridge_core::ids::SessionGeneration::new(1),
            op: OperationId::parse("turn-1").unwrap(),
            expiry_intent: crate::session_manager::WarmExpiryIntent::new(),
            seed: None,
            injects: Vec::new(),
            abort,
            agent: AgentId::parse("codex").unwrap(),
            model: Some("gpt-5.5".into()),
            effort: Some("high".into()),
            mode: Some("default".into()),
        };
        let out = coordinator
            .collect_turn(ctx("ctx-abort"), turn, "hi".into())
            .await
            .unwrap();
        assert_eq!(out.stop_reason, "cancelled");
    }

    #[tokio::test]
    async fn coordinator_turn_id_failure_returns_session_to_idle_before_backend_prompt() {
        let backend = Arc::new(FakeBackend::new(None));
        let fixture = coordinator_fixture_with_backend(Arc::new(HashMap::new()), backend.clone());
        let context = ctx("ctx-coordinator-turn-id-failure");
        let turn = fixture
            .coordinator
            .session_manager
            .checkout_turn(&context, AgentId::parse("codex").unwrap(), None, None)
            .await
            .unwrap();

        let result = fixture
            .coordinator
            .collect_turn_observed_with_attempt_and_turn_id(
                context.clone(),
                turn,
                "hi".into(),
                Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
                None,
                (Err(BridgeError::IdentityUnavailable), Default::default()),
                None,
                false,
            )
            .await;
        assert!(matches!(
            result,
            Err(AccountingFailureV1 {
                original: BridgeError::IdentityUnavailable,
                ..
            })
        ));
        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);

        for _ in 0..100 {
            if fixture
                .coordinator
                .session_manager
                .status(&context)
                .await
                .is_some_and(|status| status.state == "idle")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            fixture
                .coordinator
                .session_manager
                .status(&context)
                .await
                .unwrap()
                .state,
            "idle"
        );
        let successor = fixture
            .coordinator
            .session_manager
            .checkout_existing_turn(&context)
            .await
            .unwrap();
        fixture
            .coordinator
            .session_manager
            .finish_turn(&context, successor.generation, &successor.op)
            .await;
    }

    #[tokio::test]
    async fn coordinator_turn_id_failure_with_admitted_attempt_records_pre_prompt_failure() {
        let backend = Arc::new(FakeBackend::new(None));
        let fixture = coordinator_fixture_with_backend(Arc::new(HashMap::new()), backend.clone());
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let coordinator = fixture
            .coordinator
            .with_workflow_history(Ok(history.clone()));
        let context = ctx("ctx-coordinator-turn-id-admitted");
        let turn = coordinator
            .session_manager
            .checkout_turn(&context, AgentId::parse("codex").unwrap(), None, None)
            .await
            .unwrap();
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let mut attempt = coordinator
            .admit_direct_attempt(
                identity.clone(),
                bridge_core::workflow_history::ExecutionSurface::Mcp,
                "direct",
                "fp".into(),
                true,
            )
            .await
            .unwrap();

        let result = coordinator
            .collect_turn_observed_with_attempt_and_turn_id(
                context.clone(),
                turn,
                "hi".into(),
                Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
                Some(&mut attempt),
                (Err(BridgeError::IdentityUnavailable), Default::default()),
                None,
                false,
            )
            .await;
        assert!(matches!(
            result,
            Err(AccountingFailureV1 {
                original: BridgeError::IdentityUnavailable,
                ..
            })
        ));
        drop(attempt);
        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);

        let completed = history.completed_between(0, i64::MAX).await.unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].reservation.identity, identity);
        assert_eq!(completed[0].terminal.outcome, "failed");
        assert_eq!(completed[0].terminal.terminal_reason, "pre_prompt_failure");
        assert_eq!(completed[0].terminal.cleanup_disposition, "not_needed");
    }

    #[tokio::test]
    async fn coordinator_expires_every_sampled_structured_warm_failure_but_preserves_legacy_policy()
    {
        for (index, class) in [
            DiagnosticFailureClass::Transport,
            DiagnosticFailureClass::AgentProcess,
            DiagnosticFailureClass::Timeout,
        ]
        .into_iter()
        .enumerate()
        {
            let releases = Arc::new(AtomicUsize::new(0));
            let backend: Arc<dyn AgentBackend> = Arc::new(ErrorBackend {
                error: structured_agent_failure(class),
                releases: releases.clone(),
            });
            let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
                entry: entry(),
                backend,
                resolved: Arc::new(StdMutex::new(Vec::new())),
            });
            let coordinator = coordinator_fixture_with_registry(
                registry,
                Arc::new(ManualClock::new(1_700_000_000_000)),
            );
            let context = ctx(&format!("ctx-structured-{index}"));
            let mut params = prompt_params("fail");
            params.context = Some(context.clone());

            assert!(matches!(
                coordinator.prompt(params).await,
                Err(BridgeError::AgentFailure { .. })
            ));
            assert_eq!(releases.load(AtomicOrdering::SeqCst), 1, "{class:?}");
            assert!(coordinator.session_manager.status(&context).await.is_none());
        }

        let releases = Arc::new(AtomicUsize::new(0));
        let backend: Arc<dyn AgentBackend> = Arc::new(ErrorBackend {
            error: BridgeError::agent_crashed("legacy"),
            releases: releases.clone(),
        });
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend,
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let coordinator = coordinator_fixture_with_registry(
            registry,
            Arc::new(ManualClock::new(1_700_000_000_000)),
        );
        let context = ctx("ctx-legacy-error-policy");
        let mut params = prompt_params("fail");
        params.context = Some(context.clone());
        assert!(matches!(
            coordinator.prompt(params).await,
            Err(BridgeError::AgentCrashed { .. })
        ));
        assert_eq!(releases.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(
            coordinator
                .session_manager
                .status(&context)
                .await
                .unwrap()
                .state,
            "idle",
            "coordinator legacy errors retain their pre-R2b finish behavior"
        );
    }

    #[cfg(test)]
    mod observability_boundary_tests {
        use super::*;
        use bridge_core::domain::{AgentEntry, AgentKind, Effort, Part};
        use bridge_core::ids::{AgentId, ContextId, SessionId};
        use bridge_core::orch::{TerminalUsage, UsageSnapshot};
        use bridge_core::ports::{
            AgentBackend, AgentRegistry, BackendStream, Lease, ObsEvent, Observer, Resolved,
            TurnContext, TurnOutcome, Update,
        };
        use bridge_core::task_store::{MemoryTaskStore, TaskStore};
        use futures::stream;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Debug)]
        enum RecordedObsEvent {
            Start(TurnContext),
            Finish {
                ctx: TurnContext,
                outcome: TurnOutcome,
            },
            UsageFinalized {
                ctx: TurnContext,
                has_usage: bool,
            },
        }

        #[derive(Default)]
        struct RecordingObserver(Mutex<Vec<RecordedObsEvent>>);

        impl Observer for RecordingObserver {
            fn record(&self, e: &ObsEvent<'_>) {
                let mut g = self.0.lock().unwrap();
                match e {
                    ObsEvent::TurnStarted { ctx } => {
                        g.push(RecordedObsEvent::Start((*ctx).clone()))
                    }
                    ObsEvent::TurnFinished { ctx, outcome, .. } => {
                        g.push(RecordedObsEvent::Finish {
                            ctx: (*ctx).clone(),
                            outcome: (*outcome).clone(),
                        })
                    }
                    ObsEvent::UsageFinalized { ctx, usage, .. } => {
                        g.push(RecordedObsEvent::UsageFinalized {
                            ctx: (*ctx).clone(),
                            has_usage: usage.is_some(),
                        })
                    }
                    _ => {}
                }
            }
        }

        struct NoopLease;
        impl Lease for NoopLease {}

        struct FakeRegistry {
            backend: Arc<dyn AgentBackend>,
        }

        #[async_trait::async_trait]
        impl AgentRegistry for FakeRegistry {
            async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
                Ok(Resolved {
                    entry: Arc::new(AgentEntry {
                        id: AgentId::parse("codex").unwrap(),
                        cmd: Some("fake".to_string()),
                        base_url: None,
                        api_key_env: None,
                        args: vec![],
                        kind: AgentKind::Acp,
                        model_provider: None,
                        model: Some("gpt-5.5".to_string()),
                        effort: Some(Effort::High),
                        mode: Some("default".to_string()),
                        preflight: false,
                        fallback_models: vec![],
                        cwd: None,
                        session_cwd: None,
                        sandbox: None,
                        watchdog: None,
                        liveness: None,
                        mcp: vec![],
                        mcp_delivery: Default::default(),
                        auth_method: None,
                        pre_authenticated: false,
                        host_fallback_eligible: false,
                        rename_new_sessions: false,
                        name: None,
                        description: None,
                        tags: vec![],
                        version: None,
                        extensions: Default::default(),
                    }),
                    backend: self.backend.clone(),
                    lease: Box::new(NoopLease),
                })
            }
            fn default_id(&self) -> AgentId {
                AgentId::parse("codex").unwrap()
            }
            async fn apply(
                &self,
                _snapshot: bridge_core::domain::RegistrySnapshot,
            ) -> Result<(), BridgeError> {
                Ok(())
            }
            fn list(&self) -> Vec<AgentId> {
                vec![self.default_id()]
            }
        }

        struct UsageBackend;

        #[async_trait::async_trait]
        impl AgentBackend for UsageBackend {
            async fn prompt(
                &self,
                _session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                Ok(Box::pin(stream::iter(vec![
                    Ok(Update::Usage(UsageSnapshot {
                        used: Some(3),
                        size: Some(10),
                        cost: None,
                        terminal: Some(TerminalUsage {
                            total_tokens: 5,
                            input_tokens: Some(2),
                            output_tokens: Some(3),
                            thought_tokens: None,
                            cached_read_tokens: None,
                            cached_write_tokens: None,
                        }),
                        at_ms: 0,
                    })),
                    Ok(bridge_core::ports::Update::Text("hello".to_string())),
                    Ok(bridge_core::ports::Update::Done {
                        stop_reason: "end_turn".to_string(),
                        prefix_attestation: Default::default(),
                    }),
                ])))
            }

            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        #[tokio::test]
        async fn coordinator_collect_turn_emits_started_finished_and_usage_once() {
            let observer = Arc::new(RecordingObserver::default());
            let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
                backend: Arc::new(UsageBackend),
            });
            let sm = Arc::new(crate::session_manager::SessionManager::new(
                registry.clone(),
                std::time::Duration::from_secs(60),
            ));
            let task_store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
            let session_store: Arc<dyn bridge_core::ports::SessionStore> =
                Arc::new(super::FakeSessionStore::default());
            let coord = Coordinator::new(
                sm,
                None,
                Arc::new(std::collections::HashMap::new()),
                task_store,
                session_store,
                Arc::new(super::AllowPolicy),
                registry,
                Arc::new(crate::clock::SystemClock),
                None,
                None,
                observer.clone(),
                3,
            );

            let out = coord
                .prompt(OpParams {
                    input: "hi".to_string(),
                    context: Some(ContextId::parse("ctx-obs").unwrap()),
                    fork_from: None,
                    handoff_from: None,
                    agent: Some(AgentId::parse("codex").unwrap()),
                    model: None,
                    effort: None,
                    mode: None,
                    cwd: None,
                    workflow: None,
                    skill: None,
                })
                .await
                .unwrap();

            assert_eq!(out.text, "hello");
            let events = observer.0.lock().unwrap().clone();
            let starts: Vec<TurnContext> = events
                .iter()
                .filter_map(|event| match event {
                    RecordedObsEvent::Start(ctx) => Some(ctx.clone()),
                    _ => None,
                })
                .collect();
            let finishes: Vec<(TurnContext, TurnOutcome)> = events
                .iter()
                .filter_map(|event| match event {
                    RecordedObsEvent::Finish { ctx, outcome } => {
                        Some((ctx.clone(), outcome.clone()))
                    }
                    _ => None,
                })
                .collect();
            let usages: Vec<(TurnContext, bool)> = events
                .iter()
                .filter_map(|event| match event {
                    RecordedObsEvent::UsageFinalized { ctx, has_usage } => {
                        Some((ctx.clone(), *has_usage))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(starts.len(), 1);
            assert_eq!(finishes.len(), 1);
            assert_eq!(usages.len(), 1);
            assert_eq!(starts[0].turn_id, finishes[0].0.turn_id);
            assert_eq!(starts[0].turn_id, usages[0].0.turn_id);
            assert!(usages[0].1);
            let start_idx = events
                .iter()
                .position(|e| matches!(e, RecordedObsEvent::Start(_)))
                .expect("start event");
            let finish_idx = events
                .iter()
                .position(|e| matches!(e, RecordedObsEvent::Finish { .. }))
                .expect("finish event");
            assert!(start_idx < finish_idx);
            assert_eq!(starts[0].agent, "codex");
            assert_eq!(starts[0].model.as_deref(), Some("gpt-5.5"));
            assert_eq!(starts[0].effort.as_deref(), Some("high"));
            assert_eq!(starts[0].mode.as_deref(), Some("default"));
            assert_eq!(finishes[0].1, TurnOutcome::Success);
        }

        /// Backend that yields a Usage update then blocks forever (pending), so the
        /// guard fires mid-turn with captured usage.
        struct UsageThenIdleBackend {
            usage: UsageSnapshot,
        }

        #[async_trait::async_trait]
        impl AgentBackend for UsageThenIdleBackend {
            async fn prompt(
                &self,
                _session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                let usage = self.usage.clone();
                // Yield the usage update then block forever so the future must be dropped.
                let once = futures::stream::once(async move { Ok(Update::Usage(usage)) });
                let pending = futures::stream::pending::<Result<Update, BridgeError>>();
                Ok(Box::pin(once.chain(pending)))
            }

            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        struct PendingBackend;

        #[async_trait::async_trait]
        impl AgentBackend for PendingBackend {
            async fn prompt(
                &self,
                _session: &SessionId,
                _parts: Vec<Part>,
            ) -> Result<BackendStream, BridgeError> {
                Ok(Box::pin(futures::stream::pending()))
            }

            async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }

        fn in_flight(observer: &bridge_observ::PrometheusObserver) -> i64 {
            observer
                .endpoint()
                .render()
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("bridge_turns_in_flight "))
                .expect("in-flight gauge is registered")
                .parse()
                .expect("in-flight gauge is an integer")
        }

        #[tokio::test]
        async fn direct_prompt_metric_matches_running_then_idle_lifecycle() {
            let observer = Arc::new(
                bridge_observ::PrometheusObserver::new(bridge_observ::LabelVocabulary::default())
                    .unwrap(),
            );
            let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
                backend: Arc::new(PendingBackend),
            });
            let sm = Arc::new(crate::session_manager::SessionManager::new(
                registry.clone(),
                std::time::Duration::from_secs(60),
            ));
            let coord = Arc::new(Coordinator::new(
                sm,
                None,
                Arc::new(std::collections::HashMap::new()),
                Arc::new(MemoryTaskStore::new()),
                Arc::new(super::FakeSessionStore::default()),
                Arc::new(super::AllowPolicy),
                registry,
                Arc::new(crate::clock::SystemClock),
                None,
                None,
                observer.clone(),
                3,
            ));
            let context = ContextId::parse("ctx-metric-running").unwrap();
            let params = OpParams {
                input: "hold".into(),
                context: Some(context.clone()),
                fork_from: None,
                handoff_from: None,
                agent: Some(AgentId::parse("codex").unwrap()),
                model: None,
                effort: None,
                mode: None,
                cwd: None,
                workflow: None,
                skill: None,
            };

            let running_coord = coord.clone();
            let running = tokio::spawn(async move { running_coord.prompt(params).await });
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if in_flight(&observer) == 1
                        && coord
                            .session_manager
                            .status(&context)
                            .await
                            .is_some_and(|status| status.state == "running")
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("direct turn must become visible as running and in-flight");

            running.abort();
            let _ = running.await;
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    if in_flight(&observer) == 0
                        && coord
                            .session_manager
                            .status(&context)
                            .await
                            .is_some_and(|status| status.state == "idle")
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("dropped direct turn must return to idle and leave in-flight accounting");
        }

        #[tokio::test]
        async fn collect_turn_dropped_with_usage_emits_canceled_and_usage_finalized() {
            let usage_snap = UsageSnapshot {
                used: Some(5),
                size: Some(100),
                cost: None,
                terminal: Some(TerminalUsage {
                    total_tokens: 5,
                    input_tokens: Some(2),
                    output_tokens: Some(3),
                    thought_tokens: None,
                    cached_read_tokens: None,
                    cached_write_tokens: None,
                }),
                at_ms: 0,
            };
            let observer = Arc::new(RecordingObserver::default());
            let backend = Arc::new(UsageThenIdleBackend {
                usage: usage_snap.clone(),
            });
            let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
                backend: backend as Arc<dyn AgentBackend>,
            });
            let sm = Arc::new(crate::session_manager::SessionManager::new(
                registry.clone(),
                std::time::Duration::from_secs(60),
            ));
            let task_store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
            let session_store: Arc<dyn bridge_core::ports::SessionStore> =
                Arc::new(super::FakeSessionStore::default());
            let coord = Arc::new(Coordinator::new(
                sm,
                None,
                Arc::new(std::collections::HashMap::new()),
                task_store,
                session_store,
                Arc::new(super::AllowPolicy),
                registry,
                Arc::new(crate::clock::SystemClock),
                None,
                None,
                observer.clone(),
                3,
            ));

            let ctx_id = ContextId::parse("ctx-drop-usage").unwrap();
            let turn = coord
                .session_manager
                .checkout_turn(&ctx_id, AgentId::parse("codex").unwrap(), None, None)
                .await
                .unwrap();

            let c2 = coord.clone();
            let handle = tokio::spawn(async move {
                let _ = c2.collect_turn(ctx_id, turn, "hi".into()).await;
            });

            // Wait for TurnStarted + Usage to be processed (usage update is recorded
            // in shared_usage before the translator yields the next event).
            for _ in 0..1000 {
                if observer
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, RecordedObsEvent::Start(_)))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            // Sleep briefly to let the Usage update propagate into shared_usage before abort.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            handle.abort();
            let _ = handle.await;

            // Wait for TurnFinished to appear.
            for _ in 0..1000 {
                if observer
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, RecordedObsEvent::Finish { .. }))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }

            let events = observer.0.lock().unwrap().clone();
            let starts = events
                .iter()
                .filter(|e| matches!(e, RecordedObsEvent::Start(_)))
                .count();
            let finishes: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    RecordedObsEvent::Finish { outcome, .. } => Some(outcome.clone()),
                    _ => None,
                })
                .collect();
            let usages = events
                .iter()
                .filter(|e| matches!(e, RecordedObsEvent::UsageFinalized { .. }))
                .count();

            assert_eq!(starts, 1, "expected 1 TurnStarted");
            assert_eq!(
                finishes.len(),
                1,
                "expected 1 TurnFinished; got: {events:?}"
            );
            assert_eq!(
                finishes[0],
                TurnOutcome::Canceled,
                "outcome must be Canceled"
            );
            assert_eq!(
                usages, 1,
                "guard must emit UsageFinalized for captured usage; got: {events:?}"
            );

            // Order: TurnFinished before UsageFinalized.
            let finish_pos = events
                .iter()
                .position(|e| matches!(e, RecordedObsEvent::Finish { .. }))
                .expect("finish event");
            let usage_pos = events
                .iter()
                .position(|e| matches!(e, RecordedObsEvent::UsageFinalized { .. }))
                .expect("usage event");
            assert!(
                finish_pos < usage_pos,
                "TurnFinished must precede UsageFinalized"
            );
        }

        #[tokio::test]
        async fn turn_finish_drop_guard_without_usage_emits_explicit_no_usage() {
            let observer = Arc::new(RecordingObserver::default());
            let backend = Arc::new(FakeBackend::new(Some(Arc::new(tokio::sync::Notify::new()))));
            let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry { backend });
            let sm = Arc::new(crate::session_manager::SessionManager::new(
                registry.clone(),
                std::time::Duration::from_secs(60),
            ));
            let task_store: Arc<dyn TaskStore> = Arc::new(MemoryTaskStore::new());
            let session_store: Arc<dyn bridge_core::ports::SessionStore> =
                Arc::new(super::FakeSessionStore::default());
            let coord = Arc::new(Coordinator::new(
                sm,
                None,
                Arc::new(std::collections::HashMap::new()),
                task_store,
                session_store,
                Arc::new(super::AllowPolicy),
                registry,
                Arc::new(crate::clock::SystemClock),
                None,
                None,
                observer.clone(),
                3,
            ));

            let ctx = ContextId::parse("ctx-obs-drop").unwrap();
            let turn = coord
                .session_manager
                .checkout_turn(&ctx, AgentId::parse("codex").unwrap(), None, None)
                .await
                .unwrap();

            let c2 = coord.clone();
            let handle = tokio::spawn(async move {
                let _ = c2.collect_turn(ctx, turn, "hi".into()).await;
            });

            for _ in 0..1000 {
                if observer
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| matches!(event, RecordedObsEvent::Start(_)))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            handle.abort();
            let _ = handle.await;

            for _ in 0..1000 {
                if observer
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| matches!(event, RecordedObsEvent::Finish { .. }))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let events = observer.0.lock().unwrap().clone();
            let starts: Vec<TurnContext> = events
                .iter()
                .filter_map(|event| match event {
                    RecordedObsEvent::Start(ctx) => Some(ctx.clone()),
                    _ => None,
                })
                .collect();
            let finishes: Vec<(TurnContext, TurnOutcome)> = events
                .iter()
                .filter_map(|event| match event {
                    RecordedObsEvent::Finish { ctx, outcome } => {
                        Some((ctx.clone(), outcome.clone()))
                    }
                    _ => None,
                })
                .collect();
            let usages: Vec<(TurnContext, bool)> = events
                .iter()
                .filter_map(|event| match event {
                    RecordedObsEvent::UsageFinalized { ctx, has_usage } => {
                        Some((ctx.clone(), *has_usage))
                    }
                    _ => None,
                })
                .collect();

            assert_eq!(starts.len(), 1);
            assert_eq!(finishes.len(), 1);
            assert_eq!(starts[0].turn_id, finishes[0].0.turn_id);
            assert_eq!(finishes[0].1, TurnOutcome::Canceled);
            assert_eq!(usages.len(), 1);
            assert_eq!(starts[0].turn_id, usages[0].0.turn_id);
            assert!(!usages[0].1);
            let start_idx = events
                .iter()
                .position(|e| matches!(e, RecordedObsEvent::Start(_)))
                .expect("start event");
            let finish_idx = events
                .iter()
                .position(|e| matches!(e, RecordedObsEvent::Finish { .. }))
                .expect("finish event");
            assert!(start_idx < finish_idx);
            assert_eq!(starts[0].agent, "codex");
            assert_eq!(starts[0].model.as_deref(), Some("gpt-5.5"));
            assert_eq!(starts[0].effort.as_deref(), Some("high"));
            assert_eq!(starts[0].mode.as_deref(), Some("default"));
        }
    }

    #[tokio::test]
    async fn collect_turn_configures_turn_meta() {
        let coordinator = coordinator_fixture(Arc::new(HashMap::new())).coordinator;
        let backend = Arc::new(FakeBackend::new(None));
        let session = SessionId::parse("ctx-config-meta-g3").unwrap();
        let op = OperationId::parse("turn-config-meta").unwrap();
        let turn = crate::session_manager::WarmTurn {
            backend: backend.clone() as Arc<dyn AgentBackend>,
            session: session.clone(),
            usage_warning: None,
            generation: bridge_core::ids::SessionGeneration::new(3),
            op: op.clone(),
            expiry_intent: crate::session_manager::WarmExpiryIntent::new(),
            seed: None,
            injects: Vec::new(),
            abort: CancellationToken::new(),
            agent: AgentId::parse("codex").unwrap(),
            model: Some("gpt-5.5".into()),
            effort: Some("high".into()),
            mode: Some("default".into()),
        };

        let out = coordinator
            .collect_turn(ctx("ctx-config-meta"), turn, "hi".into())
            .await
            .unwrap();

        assert_eq!(out.stop_reason, "completed"); // collect_turn maps the backend's end_turn -> completed
        let configured = backend.configured_turns.lock().unwrap();
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].0, session);
        assert_eq!(configured[0].1.context_id.as_str(), "ctx-config-meta");
        assert_eq!(configured[0].1.generation, 3);
        assert_eq!(configured[0].1.op, op);
    }

    #[tokio::test]
    async fn dropped_turn_returns_handle_to_idle() {
        // s8 T10 review MAJOR: a turn future dropped mid-drain must return the warm handle to Idle via
        // the drop guard — else the next turn on that context is permanently HandleBusy.
        let gate = Arc::new(Notify::new());
        let fixture = coordinator_fixture_with_backend(
            Arc::new(HashMap::new()),
            Arc::new(FakeBackend::new(Some(gate.clone()))),
        );
        let coord = Arc::new(fixture.coordinator);

        let known = ctx("ctx-drop");
        let mut p = prompt_params("first");
        p.context = Some(known.clone());

        let c2 = coord.clone();
        let handle = tokio::spawn(async move {
            let _ = c2.prompt(p).await;
        });

        // Wait until the turn has checked out (handle exists) and is blocked in the gated backend.
        for _ in 0..1000 {
            if coord.session_manager.status(&known).await.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        // Drop the prompt future mid-drain (the gate is never released).
        handle.abort();

        // The guard's spawned finish_turn returns the handle to Idle: poll until a re-checkout succeeds
        // (a stranded Running handle would stay HandleBusy forever and exhaust the loop).
        let mut released = false;
        for _ in 0..1000 {
            match coord.session_manager.checkout_existing_turn(&known).await {
                Ok(_) => {
                    released = true;
                    break;
                }
                Err(BridgeError::HandleBusy) => {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                Err(other) => panic!("unexpected checkout error: {other:?}"),
            }
        }
        assert!(
            released,
            "warm handle never returned to Idle after the turn future was dropped"
        );
    }

    #[tokio::test]
    async fn run_workflow_creates_durable_task_and_returns_id() {
        let gate = Arc::new(Notify::new());
        let mut workflows = HashMap::new();
        workflows.insert(
            WorkflowId::parse("code-review").unwrap(),
            workflow("code-review"),
        );
        let fixture = coordinator_fixture_with_backend(
            Arc::new(workflows),
            Arc::new(FakeBackend::new(Some(gate))),
        );

        let id: TaskId = fixture
            .coordinator
            .run_workflow(workflow_params())
            .await
            .unwrap();
        let rec = fixture.task_store.get(&id).await.unwrap().unwrap();

        assert_eq!(rec.id, id);
        assert_eq!(rec.workflow, "code-review");
        assert_eq!(rec.status, TaskRecordStatus::Working);
        assert_eq!(rec.input, typed_code_review_input());
        assert_eq!(rec.session_cwd.as_deref(), Some("/tmp/repo"));
        assert!(rec.workflow_spec_json.is_some());
        assert!(
            fixture.task_store.create(&rec).await.is_err(),
            "task creates must be non-clobbering"
        );
    }

    #[tokio::test]
    async fn admitted_memory_workflow_persists_v2_and_freezes_offline_unavailable() {
        let gate = Arc::new(Notify::new());
        let mut workflows = HashMap::new();
        workflows.insert(
            WorkflowId::parse("code-review").unwrap(),
            workflow("code-review"),
        );
        let fixture = coordinator_fixture_with_backend(
            Arc::new(workflows),
            Arc::new(FakeBackend::new(Some(gate))),
        );
        let admission = Arc::new(bridge_workflow::admission::WorkflowAdmissionV1::new(
            fixture.coordinator.registry(),
            Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
            SessionCwd::parse("/launch").unwrap(),
            None,
        ));
        let coordinator = fixture.coordinator.with_workflow_admission(admission);

        let id = coordinator.run_workflow(workflow_params()).await.unwrap();
        let record = fixture.task_store.get(&id).await.unwrap().unwrap();
        assert_eq!(record.session_cwd, None);
        let decoded =
            crate::detached::decode_workflow_spec(record.workflow_spec_json.as_deref().unwrap())
                .unwrap();
        let crate::detached::DecodedWorkflowSpec::BoundV2(run_spec) = decoded else {
            panic!("admitted production shape must persist snapshot V2");
        };
        assert_eq!(
            run_spec.requested_session_cwd,
            Some(SessionCwd::parse("/tmp/repo").unwrap())
        );
        assert_eq!(
            run_spec.ledger_admission,
            bridge_core::execution_policy::LedgerAdmissionV1::HistoryLedgerUnavailable {
                reason: bridge_core::execution_policy::BoundedLedgerReasonV1::Open,
            }
        );
        let locator = fixture
            .task_store
            .get_attempt_locator(&id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run_spec.attempt_id, locator.identity.attempt_id);
    }

    #[tokio::test]
    async fn unsupported_structured_history_refuses_served_workflow_before_provider() {
        let mut workflows = HashMap::new();
        workflows.insert(
            WorkflowId::parse("code-review").unwrap(),
            workflow("code-review"),
        );
        let backend = Arc::new(FakeBackend::new(None));
        let fixture = coordinator_fixture_with_backend(Arc::new(workflows), backend.clone());
        let admission = Arc::new(bridge_workflow::admission::WorkflowAdmissionV1::new(
            fixture.coordinator.registry(),
            Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
            SessionCwd::parse("/launch").unwrap(),
            None,
        ));
        let coordinator = fixture
            .coordinator
            .with_workflow_admission(admission)
            .with_workflow_history(Ok(Arc::new(
                UnsupportedStructuredAdmissionHistory::default(),
            )));
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();

        let error = coordinator
            .run_workflow_with_identity(workflow_params(), identity)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            BridgeError::DurableEvidenceUnavailable {
                reason: "unsupported_configuration"
            }
        ));
        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);
        let record = fixture.task_store.get(&task).await.unwrap().unwrap();
        assert_eq!(record.status, TaskRecordStatus::Interrupted);
        assert_eq!(
            record.error.as_deref(),
            Some("unsupported history configuration")
        );
        let locator = fixture
            .task_store
            .get_attempt_locator(&task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            locator.telemetry_unavailable,
            Some(LedgerUnavailableReason::UnsupportedConfiguration),
        );
    }

    #[tokio::test]
    async fn admitted_sqlite_fail_fast_commits_trigger_before_exact_sink_replay() {
        let graph = Arc::new(WorkflowGraph {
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
            controls: Some(WorkflowControlDefaultsV1 {
                fan_out: Some(FanOutPolicyV1::FailFast),
                synthesis: Some(SynthesisModeV1::Strict),
                ..WorkflowControlDefaultsV1::default()
            }),
        });
        let backend: Arc<dyn AgentBackend> = Arc::new(ErrorBackend {
            error: BridgeError::AgentOverloaded,
            releases: Arc::new(AtomicUsize::new(0)),
        });
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend,
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let session_manager = Arc::new(SessionManager::new_with_clock(
            registry.clone(),
            Duration::from_secs(60),
            clock.clone(),
        ));
        let concrete_store = Arc::new(bridge_store::sqlite::SqliteStore::open_in_memory().unwrap());
        let task_store: Arc<dyn TaskStore> = concrete_store.clone();
        let session_store: Arc<dyn SessionStore> = Arc::new(FakeSessionStore::default());
        let policy: Arc<dyn PolicyEngine> = Arc::new(AllowPolicy);
        let admission = Arc::new(bridge_workflow::admission::WorkflowAdmissionV1::new(
            registry.clone(),
            Arc::new(bridge_workflow::admission::DirectWorkflowCheckoutPlannerV1),
            SessionCwd::parse("/tmp").unwrap(),
            None,
        ));
        let coordinator = Coordinator::new(
            session_manager,
            Some(Arc::new(WorkflowExecutor::new(registry.clone()))),
            Arc::new(HashMap::from([(
                WorkflowId::parse("code-review").unwrap(),
                graph,
            )])),
            task_store,
            session_store,
            policy,
            registry,
            clock,
            Some(SessionCwd::parse("/tmp").unwrap()),
            None,
            Arc::new(NoopObserver),
            3,
        )
        .with_workflow_admission(admission);

        let task = coordinator.run_workflow(workflow_params()).await.unwrap();
        let terminal = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let row = concrete_store.get(&task).await.unwrap().unwrap();
                if row.status != TaskRecordStatus::Working {
                    break row;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("served V2 workflow must terminalize");
        assert_eq!(terminal.status, TaskRecordStatus::Failed);

        let snapshot =
            crate::detached::decode_workflow_spec(terminal.workflow_spec_json.as_deref().unwrap())
                .unwrap();
        let crate::detached::DecodedWorkflowSpec::BoundV2(run_spec) = snapshot else {
            panic!("SQLite admission must persist V2")
        };
        assert_eq!(
            run_spec.ledger_admission,
            bridge_core::execution_policy::LedgerAdmissionV1::DurablePrimaryTaskStore
        );

        let terminals = concrete_store.node_terminal_evidence(&task).await.unwrap();
        assert_eq!(terminals.len(), 1);
        assert_eq!(terminals[0].node.as_str(), "only");
        let task_evidence = concrete_store.workflow_task_evidence(&task).await.unwrap();
        let trigger_json = task_evidence
            .policy_trigger_json
            .expect("selected trigger is durable");
        let trigger = bridge_core::execution_policy::PolicyTriggerV1::decode_canonical(
            trigger_json.as_bytes(),
        )
        .unwrap();
        let node_terminal = bridge_core::execution_policy::NodeTerminalV1::decode_canonical(
            terminals[0].terminal_json.as_bytes(),
        )
        .unwrap();
        assert_eq!(node_terminal.policy_trigger_id.as_ref(), Some(&trigger.id));

        let journal = concrete_store.journal_from(&task, -1).await.unwrap();
        let finishes = journal
            .iter()
            .filter_map(|event| match &event.kind {
                bridge_core::orch::OrchEventKind::NodeFinished {
                    terminal_json: Some(terminal),
                    policy_trigger_json: Some(trigger),
                    ..
                } => Some((terminal, trigger)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            finishes.len(),
            1,
            "sink replay must not append a second finish"
        );
        assert_eq!(finishes[0].0, &terminals[0].terminal_json);
        assert_eq!(finishes[0].1, &trigger_json);
    }
    #[tokio::test]
    async fn healthy_workflow_persists_calibration_eligible_measurements() {
        let mut workflows = HashMap::new();
        workflows.insert(
            WorkflowId::parse("code-review").unwrap(),
            workflow("code-review"),
        );
        let Fixture {
            coordinator,
            task_store,
        } = coordinator_fixture(Arc::new(workflows));
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let coordinator = coordinator.with_workflow_history(Ok(history.clone()));

        let task_id: TaskId = coordinator.run_workflow(workflow_params()).await.unwrap();
        let rows = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let rows = history.completed_between(0, i64::MAX).await.unwrap();
                if !rows.is_empty() {
                    break rows;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("workflow summary terminalizes");
        assert_eq!(
            task_store.get(&task_id).await.unwrap().unwrap().status,
            TaskRecordStatus::Completed
        );
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert!(row.reservation.workload_fingerprint_complete);
        assert!(row.terminal.telemetry_complete);
        assert!(row.terminal.monotonic_clock);
        assert_eq!(row.terminal.cleanup_disposition, "complete");
        assert_eq!(row.terminal.node_counts.completed, 1);
        assert_eq!(
            row.terminal.finalization_ms,
            row.terminal
                .end_to_end_ms
                .saturating_sub(row.terminal.queue_ms)
                .saturating_sub(row.terminal.work_ms)
                .saturating_sub(row.terminal.cleanup_ms)
        );
        assert!(row
            .terminal
            .phase_durations
            .iter()
            .any(|phase| phase.phase == "work"));
        assert!(row
            .terminal
            .phase_durations
            .iter()
            .any(|phase| phase.phase == "finalization"));

        let report = bridge_core::workflow_history::report(0, i64::MAX, &rows);
        assert_eq!(report.calibration_sample_count, 1);
    }

    #[tokio::test]
    async fn unavailable_optional_history_does_not_block_primary_workflow() {
        let mut workflows = HashMap::new();
        workflows.insert(
            WorkflowId::parse("code-review").unwrap(),
            workflow("code-review"),
        );
        let Fixture {
            coordinator,
            task_store,
        } = coordinator_fixture(Arc::new(workflows));
        let coordinator = coordinator.with_workflow_history(Err(LedgerUnavailableReason::Open));

        let supplied_identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let locator = coordinator
            .run_workflow_with_identity(workflow_params(), supplied_identity.clone())
            .await
            .unwrap();
        assert_eq!(
            locator.task_id.as_str(),
            supplied_identity.execution_id.as_str()
        );
        assert_eq!(locator.execution_id, supplied_identity.execution_id);
        assert_eq!(locator.attempt_id, supplied_identity.attempt_id);
        assert_eq!(locator.attempt_ordinal, supplied_identity.ordinal);
        assert_eq!(
            locator.parent_attempt_id,
            supplied_identity.parent_attempt_id
        );
        assert_eq!(
            locator.telemetry_unavailable,
            Some(LedgerUnavailableReason::Open)
        );
        let durable_locator = task_store
            .get_attempt_locator(&locator.task_id)
            .await
            .unwrap()
            .expect("primary task admission persists the locator");
        assert_eq!(durable_locator.identity.execution_id, locator.execution_id);
        assert_eq!(durable_locator.identity.attempt_id, locator.attempt_id);
        assert_eq!(
            durable_locator.telemetry_unavailable,
            Some(LedgerUnavailableReason::Open)
        );

        let terminal = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let record = task_store
                    .get(&locator.task_id)
                    .await
                    .unwrap()
                    .expect("primary task remains queryable");
                if record.status != TaskRecordStatus::Working {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("primary workflow completes without optional history");
        assert_eq!(terminal.status, TaskRecordStatus::Completed);
    }

    #[tokio::test]
    async fn run_workflow_rejects_untyped_input() {
        let mut workflows = HashMap::new();
        workflows.insert(
            WorkflowId::parse("code-review").unwrap(),
            workflow("code-review"),
        );
        let fixture = coordinator_fixture(Arc::new(workflows));
        let mut params = workflow_params();
        params.input = "bare workflow request".into();

        match fixture.coordinator.run_workflow(params).await {
            Err(BridgeError::TaskSpecInvalid { .. }) => {}
            Err(other) => panic!("expected TaskSpecInvalid, got {other:?}"),
            Ok(id) => panic!("expected TaskSpecInvalid, got Ok({id:?})"),
        }
    }

    #[tokio::test]
    async fn resume_reconciles_detached_and_batch_terminal_checkpoints_before_interrupting() {
        for (case, batch_id, checkpoint_ok, expected_status, expected_outcome) in [
            (
                "detached",
                None,
                true,
                TaskRecordStatus::Completed,
                "completed",
            ),
            (
                "batch",
                Some(bridge_core::ids::BatchId::parse("batch-checkpoint").unwrap()),
                false,
                TaskRecordStatus::Failed,
                "failed",
            ),
        ] {
            let graph = workflow("code-review");
            let mut workflows = HashMap::new();
            workflows.insert(graph.id.clone(), graph.clone());
            let backend = Arc::new(FakeBackend::new(None));
            let Fixture {
                coordinator,
                task_store,
            } = coordinator_fixture_with_backend(Arc::new(workflows), backend.clone());
            let history = Arc::new(MemoryWorkflowHistoryStore::new());
            let coordinator = coordinator.with_workflow_history(Ok(history.clone()));
            let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
            let task = TaskId::parse(identity.execution_id.as_str().to_owned()).unwrap();
            let locator = TaskAttemptLocator {
                identity: identity.clone(),
                telemetry_unavailable: None,
            };
            let mut record = working_record(task.clone());
            record.workflow = graph.id.as_str().to_owned();
            record.input = typed_code_review_input().to_owned();
            record.workflow_spec_json = Some(crate::detached::encode_workflow_spec(&graph));
            record.batch_id = batch_id;
            record.item_id = (case == "batch").then(|| "item-0".to_owned());
            task_store
                .create_with_attempt_locator(&record, &locator)
                .await
                .unwrap();
            history
                .reserve(&AttemptReservation {
                    identity: identity.clone(),
                    task_id: Some(task.clone()),
                    workflow: graph.id.as_str().to_owned(),
                    task_class: "workflow".into(),
                    surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                    policy: "r2f0a".into(),
                    workload_fingerprint: bridge_core::workflow_history::fingerprint_workload_shape(
                        b"checkpoint-recovery",
                    ),
                    started_ms: 1,
                    workload_fingerprint_complete: true,
                    prompt_acceptance: "dispatch_uncertain".into(),
                    pinned: false,
                })
                .await
                .unwrap();
            task_store
                .put_node_checkpoint(
                    &task,
                    &NodeId::parse("only").unwrap(),
                    "checkpoint-output",
                    checkpoint_ok,
                    2,
                )
                .await
                .unwrap();

            coordinator.resume().await.unwrap();

            let persisted = task_store.get(&task).await.unwrap().unwrap();
            assert_eq!(persisted.status, expected_status, "{case}");
            assert_eq!(
                persisted.resume_attempts, 0,
                "{case} must not mint a resume"
            );
            assert_eq!(
                task_store.get_attempt_locator(&task).await.unwrap(),
                Some(locator),
                "{case} keeps the original attempt locator"
            );
            assert_eq!(
                backend.prompt_calls.load(AtomicOrdering::SeqCst),
                0,
                "{case} checkpoint recovery cannot prompt"
            );
            let attempt = history
                .attempt(&identity.attempt_id)
                .await
                .unwrap()
                .unwrap();
            let terminal = attempt.terminal.expect("existing attempt terminalized");
            assert_eq!(terminal.outcome, expected_outcome, "{case}");
            assert_eq!(terminal.terminal_reason, "terminal_checkpoint_recovered");
            assert_ne!(terminal.outcome, "interrupted", "{case}");
        }
    }

    async fn checkpoint_recovery_fixture(
        store: Arc<OneShotPendingTaskStore>,
        fingerprint: &'static [u8],
    ) -> (
        crate::detached::DetachedDeps,
        Arc<MemoryWorkflowHistoryStore>,
        bridge_core::ids::AttemptIdentity,
        TaskId,
        TaskAttemptLocator,
    ) {
        let graph = workflow("code-review");
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        let locator = TaskAttemptLocator {
            identity: identity.clone(),
            telemetry_unavailable: None,
        };
        let mut record = working_record(task.clone());
        record.workflow = graph.id.as_str().to_owned();
        record.input = typed_code_review_input().to_owned();
        record.workflow_spec_json = Some(crate::detached::encode_workflow_spec(&graph));
        store
            .create_with_attempt_locator(&record, &locator)
            .await
            .unwrap();
        store
            .put_node_checkpoint(
                &task,
                &NodeId::parse("only").unwrap(),
                "stable-checkpoint-output",
                true,
                2,
            )
            .await
            .unwrap();

        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        history
            .reserve(&AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: graph.id.as_str().to_owned(),
                task_class: "workflow".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                policy: "r2f0a".into(),
                workload_fingerprint: bridge_core::workflow_history::fingerprint_workload_shape(
                    fingerprint,
                ),
                started_ms: 1,
                workload_fingerprint_complete: true,
                prompt_acceptance: "dispatch_uncertain".into(),
                pinned: false,
            })
            .await
            .unwrap();
        let store_dyn: Arc<dyn TaskStore> = store;
        let history_dyn: Arc<dyn WorkflowHistoryStore> = history.clone();
        let deps = crate::detached::DetachedDeps {
            task_store: store_dyn,
            executor: None,
            workflows: Arc::new(HashMap::new()),
            workflow_cancels: Arc::new(Mutex::new(HashMap::new())),
            progress_hubs: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(ManualClock::new(10)),
            observer: Arc::new(NoopObserver),
            workflow_history: Some(Ok(history_dyn)),
            workflow_admission: None,
        };
        (deps, history, identity, task, locator)
    }

    fn checkpoint_recovery_coordinator(
        store: Arc<OneShotPendingTaskStore>,
        history: Arc<MemoryWorkflowHistoryStore>,
        backend: Arc<FakeBackend>,
    ) -> Coordinator {
        let graph = workflow("code-review");
        let mut workflows = HashMap::new();
        workflows.insert(graph.id.clone(), graph);
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend,
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let session_manager = Arc::new(SessionManager::new_with_clock(
            registry.clone(),
            Duration::from_secs(60),
            clock.clone(),
        ));
        let task_store: Arc<dyn TaskStore> = store;
        let session_store: Arc<dyn SessionStore> = Arc::new(FakeSessionStore::default());
        let policy: Arc<dyn PolicyEngine> = Arc::new(AllowPolicy);
        let executor = Arc::new(WorkflowExecutor::new(registry.clone()));
        let selected_history: Arc<dyn WorkflowHistoryStore> = history;
        Coordinator::new(
            session_manager,
            Some(executor),
            Arc::new(workflows),
            task_store,
            session_store,
            policy,
            registry,
            clock,
            Some(SessionCwd::parse("/tmp").unwrap()),
            None,
            Arc::new(NoopObserver),
            3,
        )
        .with_workflow_history(Ok(selected_history))
    }

    #[tokio::test]
    async fn checkpoint_summary_replays_after_one_shot_primary_failure_on_second_boot() {
        let store = Arc::new(OneShotPendingTaskStore::new());
        let (_deps, history, identity, task, locator) =
            checkpoint_recovery_fixture(store.clone(), b"checkpoint-primary-one-shot").await;
        let backend = Arc::new(FakeBackend::new(None));
        let coordinator =
            checkpoint_recovery_coordinator(store.clone(), history.clone(), backend.clone());

        assert_eq!(
            coordinator.resume().await,
            Err(BridgeError::StoreFailure),
            "the first boot must refuse serving after the primary write failure"
        );
        let first_boot_task = store.get(&task).await.unwrap().unwrap();
        assert_eq!(first_boot_task.status, TaskRecordStatus::Working);
        let recovered_completed_ms = first_boot_task
            .last_artifact_ms
            .unwrap_or(first_boot_task.updated_ms)
            .max(1);
        assert_eq!(
            first_boot_task.resume_attempts, 0,
            "failed reconciliation must not mint a resume"
        );
        assert!(store
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .is_none());
        let first_attempt = history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            first_attempt.terminal.is_none(),
            "the optional summary must remain active until primary intent is durable"
        );

        assert_eq!(
            coordinator.resume().await,
            Ok(()),
            "the second boot must settle the exact recovered attempt"
        );
        let second_boot_task = store.get(&task).await.unwrap().unwrap();
        assert_eq!(second_boot_task.status, TaskRecordStatus::Completed);
        assert_eq!(
            second_boot_task.result.as_deref(),
            Some("stable-checkpoint-output")
        );
        assert_eq!(
            second_boot_task.resume_attempts, 0,
            "checkpoint recovery must not mint a successor attempt"
        );
        assert!(store
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            store.get_attempt_locator(&task).await.unwrap(),
            Some(locator)
        );
        let terminal = history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .expect("the second boot settles the recovered summary");
        assert_eq!(terminal.terminal_reason, "terminal_checkpoint_recovered");
        assert_eq!(terminal.completed_ms, recovered_completed_ms);
        assert_eq!(
            backend.prompt_calls.load(AtomicOrdering::SeqCst),
            0,
            "checkpoint recovery must not prompt a successor"
        );
    }

    #[tokio::test]
    async fn checkpoint_recovery_accepts_exact_pending_row_after_ambiguous_commit() {
        let store = Arc::new(OneShotPendingTaskStore::ambiguous_commit());
        let (deps, history, identity, task, locator) =
            checkpoint_recovery_fixture(store.clone(), b"checkpoint-primary-ambiguous-commit")
                .await;

        assert!(
            crate::detached::reconcile_terminal_checkpoints(&deps).await,
            "the exact pending read must recover an ambiguous write result"
        );
        let persisted = store.get(&task).await.unwrap().unwrap();
        assert_eq!(persisted.status, TaskRecordStatus::Completed);
        assert_eq!(
            persisted.result.as_deref(),
            Some("stable-checkpoint-output")
        );
        assert_eq!(persisted.resume_attempts, 0);
        assert!(store
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            store.get_attempt_locator(&task).await.unwrap(),
            Some(locator)
        );
        let terminal = history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .expect("ambiguous primary commit settles exact terminal evidence");
        assert_eq!(terminal.terminal_reason, "terminal_checkpoint_recovered");
    }

    #[tokio::test]
    async fn checkpoint_recovery_pending_read_failure_is_settled_by_next_scan() {
        let store = Arc::new(OneShotPendingTaskStore::post_commit_read_failure());
        let (deps, history, identity, task, locator) =
            checkpoint_recovery_fixture(store.clone(), b"checkpoint-primary-post-commit-read")
                .await;

        assert!(
            !crate::detached::reconcile_terminal_checkpoints(&deps).await,
            "the first boot must fail closed when the post-commit read fails"
        );
        let public = store.get(&task).await.unwrap().unwrap();
        assert_eq!(public.status, TaskRecordStatus::Working);
        assert_eq!(public.resume_attempts, 0);
        let pending = store
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .expect("the committed primary intent remains hidden and recoverable");
        assert_eq!(pending.task.id, task);
        assert_eq!(pending.task.status, TaskRecordStatus::Completed);
        assert_eq!(
            pending.task.result.as_deref(),
            Some("stable-checkpoint-output")
        );
        assert_eq!(pending.attempt_id, identity.attempt_id);
        assert_eq!(
            store.get_attempt_locator(&task).await.unwrap(),
            Some(locator)
        );
        assert!(
            history
                .attempt(&identity.attempt_id)
                .await
                .unwrap()
                .unwrap()
                .terminal
                .is_none(),
            "summary settlement must not outrun the failed exact pending read"
        );

        assert!(crate::detached::reconcile_pending_terminal_projections(&deps).await);
        let published = store.get(&task).await.unwrap().unwrap();
        assert_eq!(published.status, TaskRecordStatus::Completed);
        assert_eq!(published.resume_attempts, 0);
        assert!(store
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .is_none());
        let mut expected_terminal = pending.terminal;
        expected_terminal.prompt_acceptance = "dispatch_uncertain".to_string();
        assert_eq!(
            history
                .attempt(&identity.attempt_id)
                .await
                .unwrap()
                .unwrap()
                .terminal,
            Some(expected_terminal)
        );
    }

    #[tokio::test]
    async fn failed_checkpoint_summary_publishes_only_with_exact_primary_marker() {
        let graph = workflow("code-review");
        let mut workflows = HashMap::new();
        workflows.insert(graph.id.clone(), graph.clone());
        let backend = Arc::new(FakeBackend::new(None));
        let Fixture {
            coordinator,
            task_store,
        } = coordinator_fixture_with_backend(Arc::new(workflows), backend.clone());
        let history = Arc::new(PromptBarrierFailureHistory::default());
        history.fail_terminal.store(true, AtomicOrdering::SeqCst);
        let coordinator = coordinator.with_workflow_history(Ok(history.clone()));
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str().to_owned()).unwrap();
        let locator = TaskAttemptLocator {
            identity: identity.clone(),
            telemetry_unavailable: None,
        };
        let mut record = working_record(task.clone());
        record.workflow = graph.id.as_str().to_owned();
        record.input = typed_code_review_input().to_owned();
        record.workflow_spec_json = Some(crate::detached::encode_workflow_spec(&graph));
        task_store
            .create_with_attempt_locator(&record, &locator)
            .await
            .unwrap();
        history
            .reserve(&AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: graph.id.as_str().to_owned(),
                task_class: "workflow".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                policy: "r2f0a".into(),
                workload_fingerprint: bridge_core::workflow_history::fingerprint_workload_shape(
                    b"checkpoint-terminalization-failure",
                ),
                started_ms: 1,
                workload_fingerprint_complete: true,
                prompt_acceptance: "dispatch_uncertain".into(),
                pinned: false,
            })
            .await
            .unwrap();
        task_store
            .put_node_checkpoint(
                &task,
                &NodeId::parse("only").unwrap(),
                "checkpoint-output",
                true,
                2,
            )
            .await
            .unwrap();

        coordinator.resume().await.unwrap();

        let persisted = task_store.get(&task).await.unwrap().unwrap();
        assert_eq!(persisted.status, TaskRecordStatus::Completed);
        assert_eq!(persisted.resume_attempts, 0);
        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);
        let marked = task_store
            .get_attempt_locator(&task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(marked.identity, identity);
        assert_eq!(
            marked.telemetry_unavailable,
            Some(LedgerUnavailableReason::Io)
        );
        let attempt = history
            .inner
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            attempt.terminal.is_none(),
            "a bounded exact-attempt marker permits terminal projection without inventing a summary"
        );

        // A later boot does not silently backfill a workflow whose optional
        // summary failed after its exact primary marker became authoritative.
        history.fail_terminal.store(false, AtomicOrdering::SeqCst);
        coordinator.resume().await.unwrap();

        let persisted = task_store.get(&task).await.unwrap().unwrap();
        assert_eq!(persisted.status, TaskRecordStatus::Completed);
        assert_eq!(persisted.resume_attempts, 0);
        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);
        let attempt = history
            .inner
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert!(attempt.terminal.is_none());
    }

    #[tokio::test]
    async fn resume_without_terminal_checkpoint_interrupts_then_mints_one_successor() {
        let graph = workflow("code-review");
        let mut workflows = HashMap::new();
        workflows.insert(graph.id.clone(), graph.clone());
        let gate = Arc::new(Notify::new());
        let backend = Arc::new(FakeBackend::new(Some(gate.clone())));
        let Fixture {
            coordinator,
            task_store,
        } = coordinator_fixture_with_backend(Arc::new(workflows), backend.clone());
        let history = Arc::new(MemoryWorkflowHistoryStore::new());
        let coordinator = coordinator.with_workflow_history(Ok(history.clone()));
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str().to_owned()).unwrap();
        let locator = TaskAttemptLocator {
            identity: identity.clone(),
            telemetry_unavailable: None,
        };
        let mut record = working_record(task.clone());
        record.workflow = graph.id.as_str().to_owned();
        record.input = typed_code_review_input().to_owned();
        record.workflow_spec_json = Some(crate::detached::encode_workflow_spec(&graph));
        task_store
            .create_with_attempt_locator(&record, &locator)
            .await
            .unwrap();
        history
            .reserve(&AttemptReservation {
                identity: identity.clone(),
                task_id: Some(task.clone()),
                workflow: graph.id.as_str().to_owned(),
                task_class: "workflow".into(),
                surface: bridge_core::workflow_history::ExecutionSurface::ServedTask,
                policy: "r2f0a".into(),
                workload_fingerprint: bridge_core::workflow_history::fingerprint_workload_shape(
                    b"no-terminal-checkpoint",
                ),
                started_ms: 1,
                workload_fingerprint_complete: true,
                prompt_acceptance: "dispatch_uncertain".into(),
                pinned: false,
            })
            .await
            .unwrap();

        coordinator.resume().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.prompt_calls.load(AtomicOrdering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let winner = task_store
            .get_attempt_locator(&task)
            .await
            .unwrap()
            .unwrap();
        coordinator.resume_with_cap(1).await.unwrap();
        assert_eq!(
            task_store.get(&task).await.unwrap().unwrap().status,
            TaskRecordStatus::Working
        );
        assert!(history
            .attempt(&winner.identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .is_none());
        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if task_store
                    .get(&task)
                    .await
                    .unwrap()
                    .is_some_and(|record| record.status != TaskRecordStatus::Working)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("resumed provider attempt terminalizes");

        let original = history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .unwrap()
            .terminal
            .unwrap();
        assert_eq!(original.outcome, "interrupted");
        assert_eq!(original.terminal_reason, "process_restart");
        let current = task_store
            .get_attempt_locator(&task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.identity.ordinal, 1);
        assert_eq!(
            current.identity.parent_attempt_id,
            Some(identity.attempt_id.clone())
        );
        assert_ne!(current.identity.attempt_id, identity.attempt_id);
        assert_eq!(
            task_store
                .get(&task)
                .await
                .unwrap()
                .unwrap()
                .resume_attempts,
            1
        );
        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn governed_recovery_preserves_outstanding_task_and_batch() {
        use bridge_core::governance::*;
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("governed-recovery");
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();
        let batch = bridge_core::task_store::BatchRecord {
            id: BatchId::parse("parked-batch").unwrap(),
            workflow: "code-review".into(),
            concurrency: 1,
            total: 1,
            status: bridge_core::task_store::BatchStatus::Working,
            items_json: "[]".into(),
            error: None,
            created_ms: 1,
            updated_ms: 1,
        };
        fixture.task_store.create_batch(&batch).await.unwrap();
        let policy = BudgetPolicyV1::new(
            vec![BudgetRuleV1 {
                id: "request".into(),
                selector: BudgetSelectorV1::EachRequest,
                limits: BudgetLimitsV1 {
                    turns: Some(1),
                    terminal_tokens: None,
                },
            }],
            vec![],
        )
        .unwrap();
        let coordinator =
            fixture
                .coordinator
                .with_accounting(bridge_core::accounting::AccountingV1 {
                    budget_policy: Some(Arc::new(policy)),
                    ..bridge_core::accounting::AccountingV1::new(fixture.task_store.clone())
                });
        assert!(matches!(coordinator.resume_with_cap(3).await,
            Err(BridgeError::BudgetRefused { refusal }) if refusal.reason == BudgetRefusalReasonV1::UnsupportedRoute));
        let retained = fixture.task_store.get(&id).await.unwrap().unwrap();
        assert_eq!(retained.status, TaskRecordStatus::Working);
        assert_eq!(retained.resume_attempts, 0);
        assert_eq!(retained.updated_ms, 10);
        let retained_batch = fixture
            .task_store
            .get_batch(&batch.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retained_batch.status, batch.status);
        assert_eq!(retained_batch.updated_ms, batch.updated_ms);
    }

    /// #10 slice 4: `coordinator.resume()` is the serve boot-resume entry point that
    /// REPLACES the adapter's `resume_working_tasks`. It must scan the store and act on
    /// each `Working` task. A crashed-mid-run task with no workflow snapshot is
    /// unresumable → the resume scan finalizes it `Interrupted` (deterministic, no graph
    /// execution). This covers the coordinator's resume dispatcher over the (shared) store.
    #[tokio::test]
    async fn resume_interrupts_unresumable_working_task() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("resume-no-snapshot");
        fixture
            .task_store
            .create(&TaskRecord {
                id: id.clone(),
                workflow: "code-review".into(),
                status: TaskRecordStatus::Working,
                result: None,
                error: None,
                created_ms: 1,
                updated_ms: 1,
                last_artifact_ms: None,
                input: String::new(),
                workflow_spec_json: None, // unresumable: no snapshot to reconstruct the graph
                resume_attempts: 0,
                session_cwd: None,
                batch_id: None,
                item_id: None,
                artifacts_purged_at: None,
            })
            .await
            .unwrap();

        fixture.coordinator.resume().await.unwrap();

        let rec = fixture.task_store.get(&id).await.unwrap().unwrap();
        assert_eq!(
            rec.status,
            TaskRecordStatus::Interrupted,
            "coordinator.resume() must interrupt an unresumable working task"
        );
    }

    #[tokio::test]
    async fn reconciliation_failure_refuses_resume_before_slot_or_prompt() {
        let graph = workflow("code-review");
        let mut workflows = HashMap::new();
        workflows.insert(WorkflowId::parse("code-review").unwrap(), graph.clone());
        let backend = Arc::new(FakeBackend::new(None));
        let Fixture {
            coordinator,
            task_store,
        } = coordinator_fixture_with_backend(Arc::new(workflows), backend.clone());
        let coordinator = coordinator
            .with_workflow_history(Ok(Arc::new(ReconciliationFailureHistory::default())));

        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let id = TaskId::parse(identity.execution_id.as_str().to_owned()).unwrap();
        task_store
            .create(&TaskRecord {
                id: id.clone(),
                workflow: "code-review".into(),
                status: TaskRecordStatus::Working,
                result: None,
                error: None,
                created_ms: 1,
                updated_ms: 1,
                last_artifact_ms: None,
                input: typed_code_review_input().into(),
                workflow_spec_json: Some(crate::detached::encode_workflow_spec(&graph)),
                resume_attempts: 0,
                session_cwd: Some("/tmp/repo".into()),
                batch_id: None,
                item_id: None,
                artifacts_purged_at: None,
            })
            .await
            .unwrap();
        let locator = TaskAttemptLocator {
            identity,
            telemetry_unavailable: None,
        };
        task_store.put_attempt_locator(&id, &locator).await.unwrap();

        assert_eq!(coordinator.resume().await, Err(BridgeError::StoreFailure));

        let record = task_store.get(&id).await.unwrap().unwrap();
        assert_eq!(record.status, TaskRecordStatus::Working);
        assert_eq!(record.resume_attempts, 0);
        assert_eq!(
            task_store.get_attempt_locator(&id).await.unwrap(),
            Some(locator)
        );
        assert_eq!(backend.prompt_calls.load(AtomicOrdering::SeqCst), 0);
    }
    #[tokio::test]
    async fn pending_projection_scan_failure_closes_and_retries_serving_gate() {
        let store = Arc::new(OneShotPendingTaskStore::new());
        store.fail_next_scan();
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend: Arc::new(FakeBackend::new(None)),
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let session_manager = Arc::new(SessionManager::new_with_clock(
            registry.clone(),
            Duration::from_secs(60),
            clock.clone(),
        ));
        let task_store: Arc<dyn TaskStore> = store;
        let coordinator = Coordinator::new(
            session_manager,
            None,
            Arc::new(HashMap::new()),
            task_store,
            Arc::new(FakeSessionStore::default()),
            Arc::new(AllowPolicy),
            registry,
            clock,
            Some(SessionCwd::parse("/tmp").unwrap()),
            None,
            Arc::new(NoopObserver),
            3,
        );

        assert_eq!(coordinator.resume().await, Err(BridgeError::StoreFailure));
        assert_eq!(
            coordinator.resume().await,
            Ok(()),
            "a later healthy boot may retry the serving gate"
        );
    }

    #[tokio::test]
    async fn status_context_xor_task_id() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("task-status");
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();

        assert!(matches!(
            fixture
                .coordinator
                .status(Some(ctx("ctx-status")), Some(id.clone()))
                .await,
            Err(BridgeError::InvalidRequest { .. })
        ));
        assert!(matches!(
            fixture.coordinator.status(None, None).await,
            Err(BridgeError::InvalidRequest { .. })
        ));

        let dto = fixture
            .coordinator
            .status(None, Some(id.clone()))
            .await
            .unwrap();
        let value = serde_json::to_value(dto).unwrap();
        assert_eq!(value["kind"], "task");
        assert_eq!(value["status"], "working");
    }

    #[test]
    fn trace_refs_skip_absent_fields() {
        let value = serde_json::to_value(TraceRefs::default()).unwrap();
        assert_eq!(value, serde_json::json!({}));
    }

    #[tokio::test]
    async fn task_status_dto_omits_usage_trace_when_none() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("task-no-rows");
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();

        let dto = fixture
            .coordinator
            .status(None, Some(id.clone()))
            .await
            .unwrap();

        match dto {
            StatusDto::Task(task) => {
                let value = serde_json::to_value(task).unwrap();
                assert!(value.get("usage").is_none());
                assert!(value.get("trace").is_none());
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }
    }

    fn dto_turn_ctx(
        turn: &str,
        task: &str,
        completed_ms: i64,
    ) -> (TurnContext, TurnLogFinished, TurnLogFinalized) {
        let ctx = TurnContext {
            turn_id: bridge_core::ids::TurnId::parse(turn).unwrap(),
            session_id: ContextId::parse("ctx-dto").unwrap(),
            task_id: Some(TaskId::parse(task).unwrap()),
            workflow: Some("code-review".into()),
            node: Some("reviewer".into()),
            attempt: 0,
            agent: "codex".into(),
            model: Some("gpt-5.5".into()),
            effort: Some("high".into()),
            mode: None,
            prompt_id: Some("prompt/eval".into()),
            traceparent: None,
        };
        let finished = TurnLogFinished {
            ctx: ctx.clone(),
            started_ms: completed_ms - 10,
            completed_ms,
            latency: Duration::from_millis(10),
            ttft: None,
            outcome: TurnOutcome::Success,
        };
        let usage = TurnLogFinalized {
            ctx: ctx.clone(),
            finalization: TurnUsageFinalization::Usage(UsageSnapshot {
                used: Some(999),
                size: Some(1000),
                cost: Some(UsageCost {
                    amount: 0.50,
                    currency: "USD".into(),
                }),
                terminal: Some(TerminalUsage {
                    total_tokens: 9999,
                    input_tokens: Some(7),
                    output_tokens: Some(11),
                    thought_tokens: Some(3),
                    cached_read_tokens: Some(5),
                    cached_write_tokens: None,
                }),
                at_ms: completed_ms,
            }),
        };
        (ctx, finished, usage)
    }

    #[tokio::test]
    async fn task_usage_aggregates_from_turn_log_single_currency() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("task-usage");
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();

        for (turn, completed_ms) in [("turn-a", 10), ("turn-b", 20)] {
            let (_ctx, finished, usage) = dto_turn_ctx(turn, id.as_str(), completed_ms);
            fixture
                .task_store
                .upsert_turn_finished(&finished)
                .await
                .unwrap();
            fixture
                .task_store
                .finalize_turn_usage(&usage)
                .await
                .unwrap();
        }

        let dto = fixture
            .coordinator
            .status(None, Some(id.clone()))
            .await
            .unwrap();

        match dto {
            StatusDto::Task(task) => {
                let usage = task.usage.unwrap();
                assert_eq!(usage.used, None);
                assert_eq!(usage.size, None);
                assert_eq!(usage.cost.as_ref().unwrap().currency, "USD");
                assert!((usage.cost.as_ref().unwrap().amount - 1.0).abs() < 0.000_001);
                let terminal = usage.terminal.unwrap();
                assert_eq!(terminal.input_tokens, Some(14));
                assert_eq!(terminal.output_tokens, Some(22));
                assert_eq!(terminal.thought_tokens, Some(6));
                assert_eq!(terminal.cached_read_tokens, Some(10));
                assert_eq!(terminal.cached_write_tokens, None);
                assert_eq!(usage.at_ms, 20);
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }
    }

    #[tokio::test]
    async fn task_usage_omits_cost_for_mixed_currencies() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("task-mixed");
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();

        let (_ctx, finished, usage) = dto_turn_ctx("turn-usd", id.as_str(), 10);
        fixture
            .task_store
            .upsert_turn_finished(&finished)
            .await
            .unwrap();
        fixture
            .task_store
            .finalize_turn_usage(&usage)
            .await
            .unwrap();

        let (_ctx, finished, mut usage2) = dto_turn_ctx("turn-eur", id.as_str(), 20);
        let TurnUsageFinalization::Usage(snapshot) = &mut usage2.finalization else {
            unreachable!("dto helper always creates usage finalization")
        };
        snapshot.cost = Some(UsageCost {
            amount: 0.25,
            currency: "EUR".into(),
        });
        fixture
            .task_store
            .upsert_turn_finished(&finished)
            .await
            .unwrap();
        fixture
            .task_store
            .finalize_turn_usage(&usage2)
            .await
            .unwrap();

        let dto = fixture
            .coordinator
            .status(None, Some(id.clone()))
            .await
            .unwrap();

        match dto {
            StatusDto::Task(task) => {
                let usage = task.usage.unwrap();
                assert!(usage.cost.is_none());
                assert_eq!(usage.terminal.unwrap().input_tokens, Some(14));
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }
    }

    #[tokio::test]
    async fn task_usage_terminal_total_tokens_is_input_plus_output() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("task-total");
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();

        let (_ctx, finished, usage) = dto_turn_ctx("turn-total", id.as_str(), 10);
        fixture
            .task_store
            .upsert_turn_finished(&finished)
            .await
            .unwrap();
        fixture
            .task_store
            .finalize_turn_usage(&usage)
            .await
            .unwrap();

        let dto = fixture
            .coordinator
            .status(None, Some(id.clone()))
            .await
            .unwrap();

        match dto {
            StatusDto::Task(task) => {
                let terminal = task.usage.unwrap().terminal.unwrap();
                assert_eq!(terminal.input_tokens, Some(7));
                assert_eq!(terminal.output_tokens, Some(11));
                assert_eq!(terminal.total_tokens, 9999);
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }

        // Adding a second finished turn with no usage keeps the task's known
        // total under `usage.terminal.totalTokens` while omitting unknown splits
        // inside `usage.terminal` (never moving to `terminal_partial` on status DTOs).
        let (_ctx2, finished2, _usage2) = dto_turn_ctx("turn-no-usage", id.as_str(), 20);
        fixture
            .task_store
            .upsert_turn_finished(&finished2)
            .await
            .unwrap();
        let mixed_dto = fixture.coordinator.status(None, Some(id)).await.unwrap();
        let json = serde_json::to_value(&mixed_dto).unwrap();
        assert_eq!(json["usage"]["terminal"]["totalTokens"], 9999);
        assert!(json["usage"]["terminal"].get("inputTokens").is_none());
        assert!(json["usage"]["terminal"].get("outputTokens").is_none());
        assert!(json["usage"].get("terminal_partial").is_none());
    }

    #[tokio::test]
    async fn trace_ref_segments_are_percent_encoded() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let coordinator = fixture.coordinator.with_trace_refs_config(true, 4);
        let id = TaskId::parse("task/with?chars").unwrap();
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();

        let (_ctx, finished, usage) = dto_turn_ctx("turn/with#chars", id.as_str(), 10);
        fixture
            .task_store
            .upsert_turn_finished(&finished)
            .await
            .unwrap();
        fixture
            .task_store
            .finalize_turn_usage(&usage)
            .await
            .unwrap();

        let dto = coordinator.status(None, Some(id)).await.unwrap();

        match dto {
            StatusDto::Task(task) => {
                let trace = task.trace.unwrap();
                assert_eq!(
                    trace.journal.unwrap(),
                    "/tasks/task%2Fwith%3Fchars/journal.jsonl"
                );
                assert_eq!(trace.turns.unwrap(), vec!["/turns/turn%2Fwith%23chars"]);
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }
    }

    #[tokio::test]
    async fn task_trace_turn_refs_are_capped_but_usage_is_not() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let coordinator = fixture.coordinator.with_trace_refs_config(true, 2);
        let id = task("task-capped");
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();

        for i in 0..3 {
            let (_ctx, finished, usage) = dto_turn_ctx(&format!("turn-{i}"), id.as_str(), 10 + i);
            fixture
                .task_store
                .upsert_turn_finished(&finished)
                .await
                .unwrap();
            fixture
                .task_store
                .finalize_turn_usage(&usage)
                .await
                .unwrap();
        }

        let dto = coordinator.status(None, Some(id)).await.unwrap();

        match dto {
            StatusDto::Task(task) => {
                assert_eq!(task.trace.unwrap().turns.unwrap().len(), 2);
                assert_eq!(task.usage.unwrap().terminal.unwrap().input_tokens, Some(21));
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }
    }

    #[tokio::test]
    async fn session_status_includes_latest_warm_turn_trace_ref() {
        let registry: Arc<dyn AgentRegistry> = Arc::new(FakeRegistry {
            entry: entry(),
            backend: Arc::new(FakeBackend::new(None)),
            resolved: Arc::new(StdMutex::new(Vec::new())),
        });
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
        let session_manager = Arc::new(SessionManager::new_with_clock(
            registry.clone(),
            Duration::from_secs(60),
            clock.clone(),
        ));
        let task_store = Arc::new(MemoryTaskStore::new());
        let task_store_dyn: Arc<dyn TaskStore> = task_store.clone();
        let session_store: Arc<dyn SessionStore> = Arc::new(FakeSessionStore::default());
        let coordinator = Coordinator::new(
            session_manager.clone(),
            None,
            Arc::new(HashMap::new()),
            task_store_dyn,
            session_store,
            Arc::new(AllowPolicy),
            registry,
            clock,
            Some(SessionCwd::parse("/tmp").unwrap()),
            None,
            Arc::new(NoopObserver),
            3,
        )
        .with_trace_refs_config(true, 4);

        let ctx = ContextId::parse("ctx-warm").unwrap();
        let turn = bridge_core::ids::TurnId::parse("turn-warm-latest").unwrap();
        let turn_ctx = TurnContext {
            turn_id: turn.clone(),
            session_id: ctx.clone(),
            task_id: None,
            workflow: None,
            node: None,
            attempt: 0,
            agent: "codex".into(),
            model: None,
            effort: None,
            mode: None,
            prompt_id: None,
            traceparent: None,
        };
        task_store
            .upsert_turn_finished(&TurnLogFinished {
                ctx: turn_ctx,
                started_ms: 10,
                completed_ms: 20,
                latency: Duration::from_millis(10),
                ttft: None,
                outcome: TurnOutcome::Success,
            })
            .await
            .unwrap();

        let _ = session_manager
            .checkout_turn(&ctx, AgentId::parse("codex").unwrap(), None, None)
            .await
            .unwrap();

        let dto = coordinator.status(Some(ctx), None).await.unwrap();

        match dto {
            StatusDto::Session(session) => {
                assert_eq!(
                    session.trace.unwrap().turn.unwrap(),
                    "/turns/turn-warm-latest"
                );
            }
            StatusDto::Task(_) => panic!("expected session status"),
        }
    }

    #[tokio::test]
    async fn cancel_task_flips_durable_when_working() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("task-cancel");
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();

        assert!(fixture.coordinator.cancel_task(id.clone()).await.unwrap());
        assert!(!fixture.coordinator.cancel_task(id.clone()).await.unwrap());
        let rec = fixture.task_store.get(&id).await.unwrap().unwrap();
        assert_eq!(rec.status, TaskRecordStatus::Canceled);
    }

    #[tokio::test]
    async fn shutdown_cancels_tokens_and_releases_sessions() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let id = task("task-shutdown");
        let token = CancellationToken::new();
        fixture
            .task_store
            .create(&working_record(id.clone()))
            .await
            .unwrap();
        fixture
            .coordinator
            .workflow_cancels
            .lock()
            .await
            .insert(id.clone(), token.clone());

        let c = ctx("ctx-shutdown");
        let turn = fixture
            .coordinator
            .session_manager
            .checkout_turn(&c, AgentId::parse("codex").unwrap(), None, None)
            .await
            .unwrap();
        fixture
            .coordinator
            .session_manager
            .finish_turn(&c, turn.generation, &turn.op)
            .await;
        assert!(fixture
            .coordinator
            .session_manager
            .status(&c)
            .await
            .is_some());

        fixture.coordinator.shutdown().await;

        assert!(token.is_cancelled());
        assert_eq!(
            fixture.task_store.get(&id).await.unwrap().unwrap().status,
            TaskRecordStatus::Canceled
        );
        assert!(fixture
            .coordinator
            .session_manager
            .status(&c)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn clear_rejects_when_a_run_is_active() {
        let fixture = coordinator_fixture(Arc::new(HashMap::new()));
        let c = ctx("ctx-clear");
        fixture
            .coordinator
            .workflow_runs
            .lock()
            .await
            .insert(c.clone(), CancellationToken::new());

        assert!(matches!(
            fixture.coordinator.clear(c, false).await,
            Err(BridgeError::HandleBusy)
        ));
    }
}
