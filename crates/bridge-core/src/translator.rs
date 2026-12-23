// translator.rs — the anti-corruption core (spec §5.3, Task 11).
//
// Drives an `AgentBackend`'s `Update` stream and produces a stream of A2A-facing
// `Event`s for the SSE layer, applying the anti-corruption rules:
//   * Coalesce consecutive `Update::Text` into `Event{kind:Status}` chunks; flush
//     when accumulated text reaches `max_chunk` chars, a non-text update arrives,
//     or the stream ends.
//   * `Update::Done` -> emit a final `Event{kind:Artifact}`, then end.
//   * `Update::Permission(req)` -> consult the `PolicyEngine`. On `Ok(Approve)`
//     continue; on `Err(PermissionDenied)` persist a `PendingRequest` and end the
//     stream with `Err(PermissionRequired { request_id })` (suspend; resumable).
//   * A backend error (e.g. `FrameError`) ends the stream with that error after
//     flushing any pending coalesced text (fail the task; NO silent restart).

use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use futures::{Stream, StreamExt};

use crate::attestation::HarvestSanitizationMode;
use crate::domain::{Part, PendingKind, PendingRequest, SessionContext};
use crate::error::BridgeError;
use crate::harvest::{
    commit_harvested_completion, CompletionBodyOrigin, HarvestAuditStore, NoopHarvestAuditStore,
};
use crate::ids::{ContextId, SessionId, TaskId, TurnId};
use crate::orch::UsageSnapshot;
use crate::ports::{
    AgentBackend, BackendObservers, DiagnosticObserver, PolicyEngine, SessionStore, Update,
    STOP_REASON_CANCELLED,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Status,
    Artifact,
    Terminal,
    Usage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskOutcome {
    Completed,
    Failed,
    Canceled,
}

#[derive(Debug, Clone)]
pub struct Event {
    kind: EventKind,
    text: String,
    source: Option<String>,
    outcome: Option<TaskOutcome>,
    usage: Option<UsageSnapshot>,
    metadata: std::collections::HashMap<String, serde_json::Value>,
}

impl Event {
    pub fn kind(&self) -> &EventKind {
        &self.kind
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn text_len(&self) -> usize {
        self.text.chars().count()
    }
    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }
    pub fn with_source(mut self, s: impl Into<String>) -> Self {
        self.source = Some(s.into());
        self
    }
    pub fn metadata(&self) -> &std::collections::HashMap<String, serde_json::Value> {
        &self.metadata
    }
    pub fn with_metadata(
        mut self,
        key: impl Into<String>,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }
    pub fn outcome(&self) -> Option<TaskOutcome> {
        self.outcome
    }
    pub fn usage_snapshot(&self) -> Option<&UsageSnapshot> {
        self.usage.as_ref()
    }
    pub fn status(t: impl Into<String>) -> Self {
        Self {
            kind: EventKind::Status,
            text: t.into(),
            source: None,
            outcome: None,
            usage: None,
            metadata: std::collections::HashMap::new(),
        }
    }
    pub fn artifact(t: impl Into<String>) -> Self {
        let text = t.into();
        Self {
            kind: EventKind::Artifact,
            text,
            source: None,
            outcome: None,
            usage: None,
            metadata: std::collections::HashMap::new(),
        }
    }
    pub fn terminal(o: TaskOutcome) -> Self {
        Self {
            kind: EventKind::Terminal,
            text: String::new(),
            source: None,
            outcome: Some(o),
            usage: None,
            metadata: std::collections::HashMap::new(),
        }
    }
    pub fn usage(snap: UsageSnapshot) -> Self {
        Self {
            kind: EventKind::Usage,
            text: String::new(),
            source: None,
            outcome: None,
            usage: Some(snap),
            metadata: std::collections::HashMap::new(),
        }
    }
}

/// Selection is public before `start`: an admitted routing owner may inspect or
/// replace its own selection here. This seam grants no fallback authority.
/// Each explicit candidate gets a fresh concrete ID under the same operation.
pub struct AccountingSelectionV1 {
    pub owner: crate::ids::AttemptIdentity,
    pub concrete: crate::ids::AttemptId,
    pub attribution: crate::accounting::UsageAttributionV1,
}
impl AccountingSelectionV1 {
    pub fn new(
        owner: crate::ids::AttemptIdentity,
        attribution: crate::accounting::UsageAttributionV1,
    ) -> Result<Self, BridgeError> {
        let concrete = crate::ids::AttemptId::mint()?;
        let mut attribution = attribution;
        attribution.turn = Some(concrete.as_str().into());
        Ok(Self {
            owner,
            concrete,
            attribution,
        })
    }
    pub async fn start(
        self,
        accounting: &crate::accounting::AccountingV1,
    ) -> Result<PreparedAccountingTurnV1, BridgeError> {
        self.start_with_billing(accounting, None).await
    }

    pub async fn start_with_billing(
        self,
        accounting: &crate::accounting::AccountingV1,
        billing_snapshot: Option<&crate::accounting::BillingSnapshotV1>,
    ) -> Result<PreparedAccountingTurnV1, BridgeError> {
        self.start_with_billing_hook(accounting, billing_snapshot, |_| Ok(()))
            .await
    }

    /// Observe the admitted selection before freezing it or writing accounting.
    /// This hook receives no dispatch, fallback, or additional routing authority.
    pub async fn start_with(
        self,
        accounting: &crate::accounting::AccountingV1,
        hook: impl FnOnce(&Self) -> Result<(), BridgeError>,
    ) -> Result<PreparedAccountingTurnV1, BridgeError> {
        self.start_with_billing_hook(accounting, None, hook).await
    }

    pub async fn start_with_billing_hook(
        self,
        accounting: &crate::accounting::AccountingV1,
        billing_snapshot: Option<&crate::accounting::BillingSnapshotV1>,
        hook: impl FnOnce(&Self) -> Result<(), BridgeError>,
    ) -> Result<PreparedAccountingTurnV1, BridgeError> {
        hook(&self)?;
        let attempt = accounting
            .start_with_billing(
                &self.owner,
                self.concrete,
                self.attribution,
                billing_snapshot,
            )
            .await?;
        let attribution = attempt.attribution().clone();
        Ok(PreparedAccountingTurnV1 {
            attempt,
            attribution,
        })
    }
}

/// Frozen selection accompanying the single-use dispatch authority.
pub struct PreparedAccountingTurnV1 {
    attempt: crate::accounting::PreparedUsageAttemptV1,
    attribution: crate::accounting::UsageAttributionV1,
}
impl PreparedAccountingTurnV1 {
    /// The coordinator's provider-poll decorator supplies the sole dispatch observation.
    pub fn with_provider_poll(mut self, observed: Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.attempt.provider_poll = Some(observed);
        self
    }

    pub fn attribution(&self) -> &crate::accounting::UsageAttributionV1 {
        &self.attribution
    }
    pub async fn admit_direct(self) -> Result<Self, AccountingFailureV1> {
        Ok(Self {
            attempt: self.attempt.admit_direct().await?,
            attribution: self.attribution,
        })
    }
    pub fn is_admitted(&self) -> bool {
        self.attempt.is_admitted()
    }
    pub fn with_prompt_gate(
        mut self,
        gate: Arc<dyn crate::accounting::DirectPromptGateV1>,
    ) -> Self {
        self.attempt.set_prompt_gate(gate);
        self
    }
    pub fn into_attempt(self) -> crate::accounting::PreparedUsageAttemptV1 {
        self.attempt
    }

    pub fn matches_config(
        &self,
        model: &Option<String>,
        effort: &Option<String>,
        mode: &Option<String>,
    ) -> bool {
        (!self.is_admitted()
            || (self.attribution == *self.attempt.attribution()
                && self.attribution.turn.as_deref() == Some(self.attempt.id())))
            && self.attribution.effective_model == *model
            && self.attribution.effective_effort == *effort
            && self.attribution.effective_mode == *mode
    }
    pub async fn reject_preparation(self, original: BridgeError) -> AccountingFailureV1 {
        // Only the admitted pre-prompt gate establishes affirmative exclusion.
        // Ordinary envelopes retain the legacy, conservative replay evidence.
        let failure = if self.is_admitted() {
            AccountingFailureV1::before_prompt(original)
        } else {
            AccountingFailureV1::from(original)
        };
        failure.settle(Some(self)).await
    }
}

/// Distinct preparation outcome for governed consumers. R2 projects Canceled
/// as canceled/interrupted history; the legacy BridgeError projection is insufficient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountingPreparationExitV1 {
    Failed,
    Canceled,
}

/// Routing evidence remains caller-owned and conservative. Accounting settlement
/// cannot erase the original typed failure or manufacture replay/cleanup evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountingFailureV1 {
    pub original: BridgeError,
    pub preparation_exit: AccountingPreparationExitV1,
    pub replay: crate::routing::ReplayEvidenceV1,
    pub cleanup: crate::ports::BackendCleanupDispositionV1,
    pub persistence: Option<BridgeError>,
}
impl From<BridgeError> for AccountingFailureV1 {
    fn from(original: BridgeError) -> Self {
        Self {
            original,
            preparation_exit: AccountingPreparationExitV1::Failed,
            replay: Default::default(),
            cleanup: crate::ports::BackendCleanupDispositionV1::Unknown,
            persistence: None,
        }
    }
}
impl AccountingFailureV1 {
    /// Affirmative bridge-owned evidence: no provider future has been polled.
    pub fn before_prompt(original: BridgeError) -> Self {
        let mut failure = Self::from(original);
        failure.replay.prompt_acceptance = crate::routing::ExclusionEvidenceV1::Excluded;
        failure.replay.effects = crate::routing::ExclusionEvidenceV1::Excluded;
        failure
    }

    pub fn canceled_before_prompt() -> Self {
        let mut failure = Self::before_prompt(BridgeError::SessionExpired);
        failure.preparation_exit = AccountingPreparationExitV1::Canceled;
        failure
    }

    // The same affirmative prompt-open determination used by workflow preflight.
    // A returned stream never enters here, even if no output has been observed.
    pub(crate) fn prompt_open_failure(original: BridgeError) -> Self {
        let excluded = match &original {
            BridgeError::AgentFailure { diagnostic } => !diagnostic.prompt_may_have_been_accepted(),
            _ => false,
        };
        let mut failure = Self::from(original);
        if excluded {
            failure.replay.prompt_acceptance = crate::routing::ExclusionEvidenceV1::Excluded;
            failure.replay.effects = crate::routing::ExclusionEvidenceV1::Excluded;
        }
        failure
    }

    /// Attach the checked cleanup result from this exact attempt. This cannot
    /// upgrade unknown acceptance or effects, nor erase persistence failure.
    pub fn with_checked_cleanup(
        mut self,
        cleanup: Result<crate::ports::BackendCleanupDispositionV1, BridgeError>,
    ) -> Self {
        self.cleanup = cleanup.unwrap_or(crate::ports::BackendCleanupDispositionV1::Unknown);
        self.replay.cleanup_completed =
            self.cleanup == crate::ports::BackendCleanupDispositionV1::Complete;
        self
    }
    pub async fn settle(mut self, attempt: Option<PreparedAccountingTurnV1>) -> Self {
        if let Some(attempt) = attempt {
            if let Err(error) = attempt.attempt.preparation_failed().await {
                self.persistence = Some(error);
            }
        }
        self
    }
    /// Error-only compatibility projection. Governed adapters inspect preparation_exit
    /// first so a pre-prompt Canceled outcome becomes canceled/interrupted history.
    pub fn surfaced_error(&self) -> BridgeError {
        self.persistence.as_ref().unwrap_or(&self.original).clone()
    }
}

/// Settle only preparation failures. The original typed failure (including its
/// evidence) passes through unchanged; persistence failure stays separate until
/// the adapter projects `surfaced_error`.
pub async fn settle_usage_preparation_v1<T>(
    result: Result<T, AccountingFailureV1>,
    attempt: Option<PreparedAccountingTurnV1>,
) -> Result<(T, Option<PreparedAccountingTurnV1>), AccountingFailureV1> {
    match result {
        Ok(value) => Ok((value, attempt)),
        Err(error) => Err(error.settle(attempt).await),
    }
}

/// A retained owner may switch models only while opening a prompt. Once
/// a stream is returned it is consumed exactly once by the normal translator.
#[async_trait::async_trait]
pub trait RetainedPrompt: Send + Sync {
    async fn open(
        &self,
        backend: &crate::accounting_backend::AccountingBackendV1,
        session: &SessionId,
        parts: Vec<Part>,
        usage: PreparedAccountingTurnV1,
        observers: &mut BackendObservers,
        context: &mut crate::ports::TurnContext,
    ) -> Result<crate::ports::BackendStream, AccountingFailureV1>;
}

struct TurnCaptureV1 {
    backend: crate::accounting_backend::AccountingBackendV1,
    envelope: std::sync::Mutex<Option<PreparedAccountingTurnV1>>,
}

/// Maximum number of already-ready raw provider updates drained after an SSE
/// receiver disconnects. Enforced at the raw provider-update boundary so a single
/// large text update expanding to >64 translated status chunks cannot hide a
/// queued fatal error, and a runaway burst of empty-text or auto-approved
/// permission updates cannot spin synchronously past disconnect or starve abort.
pub const MAX_POST_DISCONNECT_READY_UPDATES: usize = 64;

/// Cooperative disconnect signal shared between an SSE producer, `Translator`,
/// and `AccountingBackendV1::capture`.
///
/// Before disconnect, `next_item` awaits the provider stream normally while
/// waking immediately if disconnect fires. After disconnect, `next_item` drains
/// up to `MAX_POST_DISCONNECT_READY_UPDATES` already-ready raw provider updates
/// (allowing local async bookkeeping such as SQLite usage writes to finish) and
/// stops cleanly as soon as the provider stream itself is `Poll::Pending` or the
/// ready-update budget is exhausted — avoiding both lost fatal errors behind
/// buffered events and hangs/starvation on an idle or runaway provider.
#[derive(Clone)]
pub struct DisconnectDrainSignal {
    disconnected: Arc<AtomicBool>,
    prompt_opened: Arc<AtomicBool>,
    stopped_on_pending: Arc<AtomicBool>,
    remaining_ready_budget: Arc<AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
    closed_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Default for DisconnectDrainSignal {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) enum NextOnDisconnect<T> {
    Item(T),
    Eof,
    StoppedPending,
}

impl DisconnectDrainSignal {
    pub fn new() -> Self {
        Self {
            disconnected: Arc::new(AtomicBool::new(false)),
            prompt_opened: Arc::new(AtomicBool::new(false)),
            stopped_on_pending: Arc::new(AtomicBool::new(false)),
            remaining_ready_budget: Arc::new(AtomicUsize::new(MAX_POST_DISCONNECT_READY_UPDATES)),
            notify: Arc::new(tokio::sync::Notify::new()),
            closed_check: None,
        }
    }

    pub fn with_closed_check(closed_check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self {
            closed_check: Some(closed_check),
            ..Self::new()
        }
    }

    fn is_disconnected(&self) -> bool {
        if self.disconnected.load(Ordering::Acquire) {
            return true;
        }
        if self.closed_check.as_ref().is_some_and(|check| check()) {
            self.disconnected.store(true, Ordering::Release);
            return true;
        }
        false
    }

    pub fn mark_disconnected(&self) {
        self.disconnected.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub(crate) fn mark_prompt_opened(&self) {
        self.prompt_opened.store(true, Ordering::Release);
    }

    pub fn is_prompt_opened(&self) -> bool {
        self.prompt_opened.load(Ordering::Acquire)
    }

    pub(crate) fn mark_stopped_on_pending(&self) {
        self.stopped_on_pending.store(true, Ordering::Release);
    }

    pub fn stopped_on_pending(&self) -> bool {
        self.stopped_on_pending.load(Ordering::Acquire)
    }

    pub(crate) async fn next_item<S>(&self, stream: &mut S) -> NextOnDisconnect<S::Item>
    where
        S: futures::Stream + Unpin,
    {
        use futures::FutureExt;

        let poll_ready = |stream: &mut S| {
            if self
                .remaining_ready_budget
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_err()
            {
                self.mark_stopped_on_pending();
                return NextOnDisconnect::StoppedPending;
            }
            match tokio::task::unconstrained(stream.next()).now_or_never() {
                Some(Some(item)) => NextOnDisconnect::Item(item),
                Some(None) => NextOnDisconnect::Eof,
                None => {
                    self.mark_stopped_on_pending();
                    NextOnDisconnect::StoppedPending
                }
            }
        };
        if self.is_disconnected() {
            return poll_ready(stream);
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_disconnected() {
            return poll_ready(stream);
        }
        tokio::select! {
            biased;
            item = stream.next() => match item {
                Some(item) => NextOnDisconnect::Item(item),
                None => NextOnDisconnect::Eof,
            },
            _ = &mut notified => poll_ready(stream),
        }
    }
}

pub struct Translator {
    transcript: Option<Arc<crate::handoff::Transcript>>,
    retained: Option<Arc<dyn RetainedPrompt>>,
    disconnect: Option<DisconnectDrainSignal>,
    max_chunk: usize,
    capture: Option<Arc<TurnCaptureV1>>,
}

fn default_turn_context(task: &TaskId, session: &SessionId) -> crate::ports::TurnContext {
    crate::ports::TurnContext {
        turn_id: TurnId::parse("translator-run").expect("fallback turn id is valid"),
        session_id: ContextId::parse(session.as_str()).unwrap_or_else(|_| {
            ContextId::parse("translator-run").expect("fallback context id is valid")
        }),
        task_id: Some(task.clone()),
        workflow: None,
        node: None,
        attempt: 0,
        agent: "translator".to_string(),
        model: None,
        effort: None,
        mode: None,
        prompt_id: None,
        traceparent: None,
    }
}

impl Translator {
    pub fn with_transcript(mut self, transcript: Option<Arc<crate::handoff::Transcript>>) -> Self {
        self.transcript = transcript;
        self
    }

    pub fn with_retained_prompt(mut self, retained: Option<Arc<dyn RetainedPrompt>>) -> Self {
        self.retained = retained;
        self
    }

    pub fn with_disconnect_signal(mut self, disconnect: Option<DisconnectDrainSignal>) -> Self {
        self.disconnect = disconnect;
        self
    }

    pub fn new() -> Self {
        Self {
            transcript: None,
            retained: None,
            disconnect: None,
            max_chunk: 1200,
            capture: None,
        }
    }

    /// A single-use capture view, never installed in registry/session storage.
    pub fn for_turn(
        backend: Arc<dyn AgentBackend>,
        attempt: Option<PreparedAccountingTurnV1>,
    ) -> Self {
        let mut translator = Self::new();
        translator.capture = Some(Arc::new(TurnCaptureV1 {
            backend: crate::accounting_backend::AccountingBackendV1::new(backend),
            envelope: std::sync::Mutex::new(attempt),
        }));
        translator
    }

    /// Settle an explicit refusal before the stream's first poll. Once dispatch
    /// consumes the envelope, interruption deliberately retains pending actuals.
    pub async fn reject_preparation(
        &self,
        mut failure: AccountingFailureV1,
    ) -> AccountingFailureV1 {
        let attempt = match &self.capture {
            Some(capture) => match capture.envelope.lock() {
                Ok(mut envelope) => envelope.take(),
                Err(_) => {
                    failure.persistence = Some(BridgeError::StoreFailure);
                    None
                }
            },
            None => None,
        };
        failure.settle(attempt).await
    }

    /// Drives `backend.prompt(session, parts)` and returns a stream of translated events.
    /// On permission-suspend, persists a PendingRequest to `store` for `task` and ends with Err.
    pub fn run<'a>(
        &self,
        backend: &'a dyn AgentBackend,
        store: &'a dyn SessionStore,
        policy: &'a dyn PolicyEngine,
        task: &'a TaskId,
        session: &'a SessionId,
        parts: Vec<Part>,
    ) -> Pin<Box<dyn Stream<Item = Result<Event, AccountingFailureV1>> + Send + 'a>> {
        self.run_observed(
            backend,
            store,
            policy,
            task,
            session,
            parts,
            Arc::new(crate::diagnostics::NoopDiagnosticObserver::default()),
            default_turn_context(task, session),
            Arc::new(NoopHarvestAuditStore),
        )
    }

    /// Drives the same translation pipeline while transferring one
    /// operation-scoped lifecycle observer into backend resolution/prompt
    /// ownership. The returned stream owns the observer for exactly as long as
    /// the backend prompt/stream is live; no backend cache or task binding may
    /// retain it after the stream is dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn run_observed<'a>(
        &self,
        backend: &'a dyn AgentBackend,
        store: &'a dyn SessionStore,
        policy: &'a dyn PolicyEngine,
        task: &'a TaskId,
        session: &'a SessionId,
        parts: Vec<Part>,
        diagnostic: Arc<dyn DiagnosticObserver>,
        turn_context: crate::ports::TurnContext,
        harvest_audit_store: Arc<dyn HarvestAuditStore>,
    ) -> Pin<Box<dyn Stream<Item = Result<Event, AccountingFailureV1>> + Send + 'a>> {
        self.run_observed_with_attempt_telemetry(
            backend,
            store,
            policy,
            task,
            session,
            parts,
            diagnostic,
            turn_context,
            harvest_audit_store,
            Arc::new(crate::attempt_activity::NoopAttemptRecorder),
            Arc::new(crate::terminal_evidence::SharedTurnEvidence::unsupported()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_observed_with_attempt_telemetry<'a>(
        &self,
        backend: &'a dyn AgentBackend,
        store: &'a dyn SessionStore,
        policy: &'a dyn PolicyEngine,
        task: &'a TaskId,
        session: &'a SessionId,
        parts: Vec<Part>,
        diagnostic: Arc<dyn DiagnosticObserver>,
        turn_context: crate::ports::TurnContext,
        harvest_audit_store: Arc<dyn HarvestAuditStore>,
        activity: Arc<dyn crate::attempt_activity::AttemptRecorder>,
        terminal_evidence: Arc<dyn crate::terminal_evidence::TerminalEvidenceSink>,
    ) -> Pin<Box<dyn Stream<Item = Result<Event, AccountingFailureV1>> + Send + 'a>> {
        let max_chunk = self.max_chunk;
        let transcript = self.transcript.clone();
        let retained = self.retained.clone();
        let disconnect = self.disconnect.clone();
        let mut turn_context = turn_context;
        let capture = self.capture.clone();
        Box::pin(async_stream::try_stream! {
            let mut observers = BackendObservers::diagnostic_only(diagnostic)
                .with_attempt_telemetry(activity, terminal_evidence.clone());
            let recording=transcript.as_ref().map(|log|log.start(&parts));
            if let Some(log)=transcript{ observers.rich=Some(log); }
            let captured = capture.is_some();
            let mut stream = match capture {
                Some(capture) => {
                    let mut envelope = {
                        let result = capture.envelope.lock().map(|mut pending| pending.take())
                            .map_err(|_| BridgeError::StoreFailure);
                        result?.ok_or(BridgeError::StoreFailure)?
                    };
                    if envelope.attribution.agent != turn_context.agent || !envelope.matches_config(&turn_context.model, &turn_context.effort, &turn_context.mode) {
                        Err(envelope.reject_preparation(BridgeError::ConfigMismatch { field: "accounting selection" }).await)?;
                        unreachable!();
                    }
                    envelope.attempt = envelope.attempt.with_disconnect_signal(disconnect.clone());
                    let opened = match retained {
                        Some(owner) if !envelope.is_admitted() => owner.open(
                            &capture.backend, session, parts, envelope, &mut observers, &mut turn_context,
                        ).await?,
                        _ => capture.backend.prompt_prepared_v1(
                            session, parts, envelope.attempt, Some(observers.clone()),
                        ).await?,
                    };
                    if let Some(sig) = &disconnect {
                        sig.mark_prompt_opened();
                    }
                    opened
                }
                None => {
                    let opened = backend.prompt_with_observers(session, parts, observers.clone()).await
                        .map_err(AccountingFailureV1::prompt_open_failure)?;
                    if let Some(sig) = &disconnect {
                        sig.mark_prompt_opened();
                    }
                    opened
                }
            };
            // Accumulated text awaiting flush as a Status chunk.
            let mut acc = String::new();
            // Full text emitted by the backend, used as the Artifact payload on Done.
            let mut artifact_text = String::new();
            let mut saw_text_delta = false;

            loop {
                let item = if !captured {
                    if let Some(sig) = &disconnect {
                        match sig.next_item(&mut stream).await {
                            NextOnDisconnect::Item(item) => item,
                            NextOnDisconnect::Eof => break,
                            NextOnDisconnect::StoppedPending => return,
                        }
                    } else {
                        match stream.next().await {
                            Some(item) => item,
                            None => break,
                        }
                    }
                } else {
                    match stream.next().await {
                        Some(item) => item,
                        None => {
                            if disconnect
                                .as_ref()
                                .is_some_and(DisconnectDrainSignal::stopped_on_pending)
                            {
                                return;
                            }
                            break;
                        }
                    }
                };
                match item {
                    Ok(Update::Text(t)) => {
                        saw_text_delta = true;
                        if let Some(r)=&recording {r.assistant(&t);}
                        artifact_text.push_str(&t);
                        acc.push_str(&t);
                        // Flush as many full chunks as the accumulator allows.
                        while acc.chars().count() >= max_chunk {
                            let chunk: String = acc.chars().take(max_chunk).collect();
                            acc = acc.chars().skip(max_chunk).collect();
                            yield Event::status(chunk);
                        }
                    }
                    Ok(Update::FinalAnswer(t)) => {
                        saw_text_delta = true;
                        if !t.is_empty() {
                            observers.terminal_evidence.record_deliverable_final();
                        }
                        if let Some(r)=&recording {r.assistant(&t);}
                        artifact_text.push_str(&t);
                        acc.push_str(&t);
                        while acc.chars().count() >= max_chunk {
                            let chunk: String = acc.chars().take(max_chunk).collect();
                            acc = acc.chars().skip(max_chunk).collect();
                            yield Event::status(chunk);
                        }
                    }
                    Ok(Update::Permission(req)) => {
                        // Flush pending text before handling the permission boundary.
                        if !acc.is_empty() {
                            let chunk = std::mem::take(&mut acc);
                            yield Event::status(chunk);
                        }
                        let ctx = SessionContext;
                        match policy.decide(&req, &ctx) {
                            Ok(_) => {
                                // Non-interactive / auto-approved: continue the stream.
                            }
                            Err(_) => {
                                // Interactive / unresolvable: persist pending + suspend.
                                let pending = PendingRequest {
                                    request_id: req.request_id.clone(),
                                    kind: PendingKind::Permission,
                                };
                                store.put_pending(task, &pending).await?;
                                Err(BridgeError::PermissionRequired {
                                    request_id: req.request_id.clone(),
                                })?;
                            }
                        }
                    }
                    Ok(Update::Usage(snap)) => {
                        yield Event::usage(snap);
                    }
                    Ok(Update::Done { stop_reason, prefix_attestation }) => {
                        // Flush any pending coalesced text first.
                        if !acc.is_empty() {
                            let chunk = std::mem::take(&mut acc);
                            yield Event::status(chunk);
                        }
                        // A user-cancelled turn ends with stop_reason == STOP_REASON_CANCELLED
                        // (the ACP wire string for StopReason::Cancelled). Detect it
                        // BEFORE moving `stop_reason` into the artifact payload, so we
                        // can emit a terminal Canceled signal after the artifact.
                        let cancelled = stop_reason == STOP_REASON_CANCELLED;
                        // Final artifact carries the committed effective body. The
                        // `saw_text_delta == false` branch audits `stop_reason` as
                        // bridge-synthetic and never submits it to cut validation.
                        let (payload, origin) = if saw_text_delta {
                            (artifact_text, CompletionBodyOrigin::ModelText)
                        } else {
                            (stop_reason, CompletionBodyOrigin::BridgeStopReasonWithoutText)
                        };
                        let committed = commit_harvested_completion(
                            &turn_context,
                            HarvestSanitizationMode::Off,
                            &backend.prefix_attestation_capability(),
                            &turn_context.agent,
                            origin,
                            payload,
                            prefix_attestation,
                            harvest_audit_store.as_ref(),
                        )
                        .await.map_err(BridgeError::from)?;
                        if let Some(r)=&recording {r.end(if cancelled {"cancelled"} else {"completed"});}
                        yield Event::artifact(committed.effective_body);
                        // A cancelled Done drives a terminal Canceled outcome so the
                        // local-backend producer reports Canceled (not Completed) to the
                        // A2A caller. A normal end_turn emits no terminal here, leaving
                        // the producer's clean-end -> Completed mapping intact.
                        if cancelled {
                            yield Event::terminal(TaskOutcome::Canceled);
                        }
                        return;
                    }
                    Err(e) => {
                        // Flush pending text as a Status event, then fail (no restart).
                        if !acc.is_empty() {
                            let chunk = std::mem::take(&mut acc);
                            yield Event::status(chunk);
                        }
                        Err(e)?;
                    }
                }
            }
            // A direct-unary producer must terminate with Done or a structured
            // error. Preserve already-emitted commentary, then fail explicitly;
            // clean EOF is never implicit completion.
            if !acc.is_empty() {
                yield Event::status(acc);
            }
            Err(BridgeError::MissingTerminal)?;
        })
    }
}

impl Default for Translator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod v25ev {
    use super::*;
    #[test]
    fn event_ctors() {
        // Test with &str (str-to-String coercion path).
        assert_eq!(Event::status("a").kind(), &EventKind::Status);
        assert_eq!(Event::artifact("b").text(), "b");
        // Test with String (owned path).
        assert_eq!(Event::status(String::from("c")).kind(), &EventKind::Status);
        assert_eq!(Event::artifact(String::from("d")).text(), "d");
        // Verify text() and text_len() via constructed events.
        let s = Event::status("hello");
        assert_eq!(s.text(), "hello");
        assert_eq!(s.text_len(), 5);
        let a = Event::artifact("world!");
        assert_eq!(a.text(), "world!");
        assert_eq!(a.text_len(), 6);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::*;
    use crate::error::BridgeError;
    use crate::ids::{SessionId, TaskId};
    use crate::ports::*;
    use futures::StreamExt;
    use std::collections::HashMap;
    use std::sync::{Mutex, Weak};

    struct FakeBackend {
        items: Mutex<Option<Vec<Result<Update, BridgeError>>>>,
    }
    impl FakeBackend {
        fn new(v: Vec<Result<Update, BridgeError>>) -> Self {
            Self {
                items: Mutex::new(Some(v)),
            }
        }
    }
    #[async_trait::async_trait]
    impl AgentBackend for FakeBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let v = self.items.lock().unwrap().take().unwrap();
            Ok(Box::pin(tokio_stream::iter(v)))
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct MarkerDiagnosticObserver;

    #[async_trait::async_trait]
    impl DiagnosticObserver for MarkerDiagnosticObserver {
        async fn record(
            &self,
            _event: crate::diagnostics::DiagnosticEvent,
        ) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct CompositeOnlyBackend {
        diagnostics: Mutex<Vec<Weak<dyn DiagnosticObserver>>>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for CompositeOnlyBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            panic!("run_observed must use prompt_with_observers")
        }

        async fn prompt_with_observers(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
            observers: BackendObservers,
        ) -> Result<BackendStream, BridgeError> {
            assert!(observers.rich.is_none(), "translator owns no rich sink");
            self.diagnostics
                .lock()
                .unwrap()
                .push(Arc::downgrade(&observers.diagnostic));
            Ok(Box::pin(tokio_stream::iter(vec![Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            })])))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeStore {
        pending: Mutex<HashMap<String, PendingRequest>>,
        peer_tasks: Mutex<HashMap<String, crate::domain::PeerTaskId>>,
        cancels: Mutex<std::collections::HashSet<String>>,
    }
    #[async_trait::async_trait]
    impl SessionStore for FakeStore {
        async fn put(&self, _t: &TaskId, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn session_for(&self, _t: &TaskId) -> Result<Option<SessionId>, BridgeError> {
            Ok(None)
        }
        async fn put_pending(&self, t: &TaskId, r: &PendingRequest) -> Result<(), BridgeError> {
            self.pending
                .lock()
                .unwrap()
                .insert(t.as_str().into(), r.clone());
            Ok(())
        }
        async fn take_pending(&self, t: &TaskId) -> Result<Option<PendingRequest>, BridgeError> {
            Ok(self.pending.lock().unwrap().remove(t.as_str()))
        }
        async fn set_peer_task(
            &self,
            t: &TaskId,
            peer: &crate::domain::PeerTaskId,
        ) -> Result<(), BridgeError> {
            self.peer_tasks
                .lock()
                .unwrap()
                .insert(t.as_str().into(), peer.clone());
            Ok(())
        }
        async fn peer_task_for(
            &self,
            t: &TaskId,
        ) -> Result<Option<crate::domain::PeerTaskId>, BridgeError> {
            Ok(self.peer_tasks.lock().unwrap().get(t.as_str()).cloned())
        }
        async fn request_cancel(&self, t: &TaskId) -> Result<(), BridgeError> {
            self.cancels.lock().unwrap().insert(t.as_str().into());
            Ok(())
        }
        async fn cancel_requested(&self, t: &TaskId) -> Result<bool, BridgeError> {
            Ok(self.cancels.lock().unwrap().contains(t.as_str()))
        }
        async fn set_fanout(&self, _t: &TaskId) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn is_fanout(&self, _t: &TaskId) -> Result<bool, BridgeError> {
            Ok(false)
        }
    }

    // approves non-interactive, denies interactive (mirrors AutoPolicy)
    struct AutoApprove;
    impl PolicyEngine for AutoApprove {
        fn decide(
            &self,
            req: &PermissionRequest,
            _c: &SessionContext,
        ) -> Result<PermissionDecision, BridgeError> {
            if req.interactive {
                Err(BridgeError::PermissionDenied)
            } else {
                Ok(PermissionDecision::Approve)
            }
        }
    }

    fn ids() -> (TaskId, SessionId) {
        (TaskId::parse("t").unwrap(), SessionId::parse("s").unwrap())
    }

    struct OpenFailure(BridgeError);
    #[async_trait::async_trait]
    impl AgentBackend for OpenFailure {
        async fn prompt(&self, _: &SessionId, _: Vec<Part>) -> Result<BackendStream, BridgeError> {
            Err(self.0.clone())
        }
        async fn cancel(&self, _: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn replay_evidence_requires_affirmative_open_rejection_and_checked_cleanup() {
        use crate::ports::BackendCleanupDispositionV1 as Cleanup;
        use crate::routing::ExclusionEvidenceV1::{Excluded, Unknown};
        let (task, session) = ids();
        let store = FakeStore::default();
        for accepted in [false, true] {
            let diagnostic = serde_json::from_value(serde_json::json!({
                "schema_version": 1, "failed_phase": "prompt_start",
                "class": "quota_exhausted", "disposition": "fatal",
                "code": "upstream.quota_exhausted", "summary": "rejected", "causes": [],
                "stderr_observed": false, "stderr_line_count": 0,
                "prompt_may_have_been_accepted": accepted
            }))
            .unwrap();
            let error = BridgeError::AgentFailure {
                diagnostic: Box::new(diagnostic),
            };
            let backend = OpenFailure(error.clone());
            let f = Translator::new()
                .run(&backend, &store, &AutoApprove, &task, &session, vec![])
                .next()
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(f.original, error);
            assert!(!f.replay.cleanup_completed);
            for cleanup in [
                Ok(Cleanup::Complete),
                Ok(Cleanup::Unknown),
                Err(BridgeError::StoreFailure),
            ] {
                let checked = f.clone().with_checked_cleanup(cleanup.clone());
                assert_eq!(
                    checked.replay.prompt_acceptance,
                    if accepted { Unknown } else { Excluded }
                );
                assert_eq!(checked.replay.effects, checked.replay.prompt_acceptance);
                assert_eq!(
                    checked.replay.cleanup_completed,
                    cleanup == Ok(Cleanup::Complete)
                );
            }
            // Even an empty opened stream followed by the same diagnostic cannot prove exclusion.
            let backend = FakeBackend::new(vec![Err(error)]);
            let f = Translator::new()
                .run(&backend, &store, &AutoApprove, &task, &session, vec![])
                .next()
                .await
                .unwrap()
                .unwrap_err()
                .with_checked_cleanup(Ok(Cleanup::Complete));
            assert_eq!(f.replay.prompt_acceptance, Unknown);
        }
    }

    #[tokio::test]
    async fn happy_path_status_then_artifact() {
        let be = FakeBackend::new(vec![
            Ok(Update::Text("PONG".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<_> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect()
            .await;
        let evs: Vec<Event> = evs.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(evs.first().unwrap().kind(), &EventKind::Status);
        assert!(evs.iter().any(|e| e.kind() == &EventKind::Artifact));
    }

    #[tokio::test]
    async fn run_observed_forwards_exact_diagnostic_and_releases_it_after_stream() {
        let backend = CompositeOnlyBackend::default();
        let store = FakeStore::default();
        let policy = AutoApprove;
        let (task, session) = ids();
        let observer: Arc<dyn DiagnosticObserver> = Arc::new(MarkerDiagnosticObserver);
        let weak = Arc::downgrade(&observer);

        let events = Translator::new()
            .run_observed(
                &backend,
                &store,
                &policy,
                &task,
                &session,
                vec![],
                observer.clone(),
                default_turn_context(&task, &session),
                Arc::new(NoopHarvestAuditStore),
            )
            .collect::<Vec<_>>()
            .await;

        assert_eq!(events.len(), 1);
        assert!(events[0].is_ok());
        let seen = backend.diagnostics.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0]
                .upgrade()
                .as_ref()
                .is_some_and(|captured| Arc::ptr_eq(captured, &observer)),
            "translator must forward the caller-owned observer"
        );
        drop(seen);
        drop(observer);
        assert!(
            weak.upgrade().is_none(),
            "translator/backend must not retain the operation observer"
        );
    }

    #[tokio::test]
    async fn usage_update_emits_usage_event_and_not_artifact_text() {
        let be = FakeBackend::new(vec![
            Ok(Update::Usage(UsageSnapshot {
                used: Some(7),
                size: Some(9),
                cost: None,
                terminal: None,
                at_ms: 0,
            })),
            Ok(Update::Text("body".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<Event> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        let usage = evs
            .iter()
            .find(|e| e.kind() == &EventKind::Usage)
            .expect("usage event");
        assert_eq!(usage.usage_snapshot().and_then(|s| s.used), Some(7));
        assert_eq!(usage.text(), "");

        let artifact = evs
            .iter()
            .rev()
            .find(|e| e.kind() == &EventKind::Artifact)
            .expect("artifact event");
        assert_eq!(artifact.text(), "body");
    }

    #[tokio::test]
    async fn multi_chunk_artifact_carries_full_text() {
        let be = FakeBackend::new(vec![
            Ok(Update::Text("AL".into())),
            Ok(Update::Text("PH".into())),
            Ok(Update::Text("A".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<Event> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        let artifact = evs
            .iter()
            .rev()
            .find(|e| e.kind() == &EventKind::Artifact)
            .expect("artifact event");
        assert_eq!(artifact.text(), "ALPHA");
    }

    #[tokio::test]
    async fn empty_text_delta_produces_empty_artifact() {
        let be = FakeBackend::new(vec![
            Ok(Update::Text(String::new())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<Event> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        let artifact = evs
            .iter()
            .rev()
            .find(|e| e.kind() == &EventKind::Artifact)
            .expect("artifact event");
        assert_eq!(artifact.text(), "");
    }

    #[tokio::test]
    async fn coalesces_and_caps_chunks_at_1200() {
        // 50 updates of 40 chars = 2000 chars -> coalesced into >=2 Status chunks,
        // each <=1200 chars, far fewer than 50 events. The final Artifact carries
        // the full text and is not capped.
        let mut v: Vec<Result<Update, BridgeError>> =
            (0..50).map(|_| Ok(Update::Text("x".repeat(40)))).collect();
        v.push(Ok(Update::Done {
            stop_reason: "end_turn".into(),
            prefix_attestation: Default::default(),
        }));
        let be = FakeBackend::new(v);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<Event> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let status = evs
            .iter()
            .filter(|e| e.kind() == &EventKind::Status)
            .count();
        assert!((2..50).contains(&status), "status events: {status}");
        assert!(evs
            .iter()
            .filter(|e| e.kind() == &EventKind::Status)
            .all(|e| e.text_len() <= 1200));
        let artifact = evs
            .iter()
            .rev()
            .find(|e| e.kind() == &EventKind::Artifact)
            .expect("artifact event");
        assert_eq!(artifact.text_len(), 2000);
    }

    #[tokio::test]
    async fn large_output_keeps_full_artifact_and_caps_status_chunks() {
        // A single large delta (3001 chars) must coalesce into the 1200/1200/601
        // chunking contract: two Status flushes while the delta is processed, plus
        // a trailing flush of the remainder on Done. The final Artifact still
        // carries the complete, uncapped text.
        let expected = "x".repeat(3_001);
        let be = FakeBackend::new(vec![
            Ok(Update::Text(expected.clone())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<Event> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        let status: Vec<&Event> = evs
            .iter()
            .filter(|e| e.kind() == &EventKind::Status)
            .collect();
        assert_eq!(status.len(), 3, "status events: {status:?}");
        assert!(status.iter().all(|e| e.text_len() <= 1200));
        let joined: String = status.iter().map(|e| e.text()).collect();
        assert_eq!(joined, expected);

        let artifact = evs
            .iter()
            .rev()
            .find(|e| e.kind() == &EventKind::Artifact)
            .expect("artifact event");
        assert_eq!(artifact.text(), expected);
    }

    #[tokio::test]
    async fn interactive_permission_suspends_and_persists_pending() {
        let be = FakeBackend::new(vec![Ok(Update::Permission(PermissionRequest::with_id(
            "r1", true,
        )))]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let last = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .pop()
            .unwrap();
        assert_eq!(
            last.unwrap_err().original,
            BridgeError::PermissionRequired {
                request_id: "r1".into()
            }
        );
        assert_eq!(st.take_pending(&t).await.unwrap().unwrap().request_id, "r1");
    }

    #[tokio::test]
    async fn non_interactive_permission_is_auto_approved_and_continues() {
        let be = FakeBackend::new(vec![
            Ok(Update::Permission(PermissionRequest::with_id("r2", false))),
            Ok(Update::Text("after".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<_> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await;
        assert!(evs.last().unwrap().is_ok()); // completed, not suspended
        assert!(st.take_pending(&t).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn frame_error_fails_no_restart() {
        let be = FakeBackend::new(vec![
            Ok(Update::Text("partial".into())),
            Err(BridgeError::FrameError),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let items: Vec<_> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect()
            .await;
        assert_eq!(
            &items.last().unwrap().as_ref().unwrap_err().original,
            &BridgeError::FrameError
        );
    }

    #[tokio::test]
    async fn stream_ends_without_done_flushes_then_reports_missing_terminal() {
        // No Done frame: trailing commentary remains observable, but EOF is a
        // typed terminal failure rather than an implicit success.
        let be = FakeBackend::new(vec![Ok(Update::Text("trailing".into()))]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs = Translator::default()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await;
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].as_ref().unwrap().kind(), &EventKind::Status);
        assert_eq!(evs[0].as_ref().unwrap().text(), "trailing");
        assert_eq!(
            &evs[1].as_ref().unwrap_err().original,
            &BridgeError::MissingTerminal
        );
    }

    #[tokio::test]
    async fn r2f0b_commentary_text_does_not_prove_deliverable_final() {
        let backend = FakeBackend::new(vec![
            Ok(Update::Text("commentary only".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let store = FakeStore::default();
        let policy = AutoApprove;
        let (task, session) = ids();
        let evidence = Arc::new(crate::terminal_evidence::SharedTurnEvidence::unsupported());
        let events = Translator::new()
            .run_observed_with_attempt_telemetry(
                &backend,
                &store,
                &policy,
                &task,
                &session,
                vec![],
                Arc::new(MarkerDiagnosticObserver),
                default_turn_context(&task, &session),
                Arc::new(NoopHarvestAuditStore),
                Arc::new(crate::attempt_activity::NoopAttemptRecorder),
                evidence.clone(),
            )
            .collect::<Vec<_>>()
            .await;
        assert!(events.into_iter().all(|event| event.is_ok()));
        assert!(
            !crate::terminal_evidence::TerminalEvidenceSink::deliverable_final_present(
                evidence.as_ref(),
            ),
            "commentary must not manufacture final delivery"
        );
    }
    #[tokio::test]
    async fn r2f0b_commentary_then_failure_does_not_prove_direct_delivery() {
        let backend = FakeBackend::new(vec![
            Ok(Update::Text("commentary before failure".into())),
            Err(BridgeError::AgentTimedOut),
        ]);
        let store = FakeStore::default();
        let policy = AutoApprove;
        let (task, session) = ids();
        let evidence = Arc::new(crate::terminal_evidence::SharedTurnEvidence::unsupported());
        let events = Translator::new()
            .run_observed_with_attempt_telemetry(
                &backend,
                &store,
                &policy,
                &task,
                &session,
                vec![],
                Arc::new(MarkerDiagnosticObserver),
                default_turn_context(&task, &session),
                Arc::new(NoopHarvestAuditStore),
                Arc::new(crate::attempt_activity::NoopAttemptRecorder),
                evidence.clone(),
            )
            .collect::<Vec<_>>()
            .await;
        assert!(events.last().is_some_and(Result::is_err));
        assert!(
            !crate::terminal_evidence::TerminalEvidenceSink::deliverable_final_present(
                evidence.as_ref(),
            )
        );
    }

    #[tokio::test]
    async fn r2f0b_only_nonempty_final_answer_proves_direct_delivery() {
        for (final_text, expected) in [("", false), ("answer", true)] {
            let backend = FakeBackend::new(vec![
                Ok(Update::Text("commentary".into())),
                Ok(Update::FinalAnswer(final_text.into())),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ]);
            let store = FakeStore::default();
            let policy = AutoApprove;
            let (task, session) = ids();
            let evidence = Arc::new(crate::terminal_evidence::SharedTurnEvidence::unsupported());
            let events = Translator::new()
                .run_observed_with_attempt_telemetry(
                    &backend,
                    &store,
                    &policy,
                    &task,
                    &session,
                    vec![],
                    Arc::new(MarkerDiagnosticObserver),
                    default_turn_context(&task, &session),
                    Arc::new(NoopHarvestAuditStore),
                    Arc::new(crate::attempt_activity::NoopAttemptRecorder),
                    evidence.clone(),
                )
                .collect::<Vec<_>>()
                .await;
            assert!(events.into_iter().all(|event| event.is_ok()));
            assert_eq!(
                crate::terminal_evidence::TerminalEvidenceSink::deliverable_final_present(
                    evidence.as_ref(),
                ),
                expected,
            );
        }
    }

    #[tokio::test]
    async fn done_with_no_text_uses_stop_reason_as_artifact() {
        // Done arriving with no prior text -> Artifact payload falls back to
        // stop_reason. A "ran_out_of_turns" (non-cancel) stop_reason yields ONLY the
        // artifact (no terminal frame); the producer maps clean-end -> Completed.
        let be = FakeBackend::new(vec![Ok(Update::Done {
            stop_reason: "ran_out_of_turns".into(),
            prefix_attestation: Default::default(),
        })]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evidence = Arc::new(crate::terminal_evidence::SharedTurnEvidence::unsupported());
        let evs: Vec<Event> = Translator::new()
            .run_observed_with_attempt_telemetry(
                &be,
                &st,
                &pol,
                &t,
                &s,
                vec![],
                Arc::new(MarkerDiagnosticObserver),
                default_turn_context(&t, &s),
                Arc::new(NoopHarvestAuditStore),
                Arc::new(crate::attempt_activity::NoopAttemptRecorder),
                evidence.clone(),
            )
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].kind(), &EventKind::Artifact);
        assert_eq!(evs[0].text(), "ran_out_of_turns");
        assert!(
            !crate::terminal_evidence::TerminalEvidenceSink::deliverable_final_present(
                evidence.as_ref(),
            ),
            "a bridge-synthetic stop reason is not delivered model text"
        );
    }

    #[tokio::test]
    async fn done_cancelled_emits_artifact_then_terminal_canceled() {
        // A user-cancelled turn ends with Update::Done{stop_reason:"cancelled"}.
        // The translator emits the final artifact, then a terminal Canceled event so
        // the local-backend producer reports Canceled (not Completed) to the caller.
        let be = FakeBackend::new(vec![
            Ok(Update::Text("partial".into())),
            Ok(Update::Done {
                stop_reason: "cancelled".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<Event> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        // ... Status("partial"), Artifact("partial"), Terminal(Canceled).
        let artifact = evs
            .iter()
            .find(|e| e.kind() == &EventKind::Artifact)
            .expect("artifact event");
        assert_eq!(artifact.text(), "partial");
        let last = evs.last().unwrap();
        assert_eq!(last.kind(), &EventKind::Terminal);
        assert_eq!(last.outcome(), Some(TaskOutcome::Canceled));
    }

    #[tokio::test]
    async fn cancelled_multi_chunk_artifact_carries_full_partial_text() {
        let be = FakeBackend::new(vec![
            Ok(Update::Text("PAR".into())),
            Ok(Update::Text("TIAL".into())),
            Ok(Update::Done {
                stop_reason: STOP_REASON_CANCELLED.into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<Event> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        let artifact = evs
            .iter()
            .find(|e| e.kind() == &EventKind::Artifact)
            .expect("artifact event");
        assert_eq!(artifact.text(), "PARTIAL");
        let last = evs.last().unwrap();
        assert_eq!(last.kind(), &EventKind::Terminal);
        assert_eq!(last.outcome(), Some(TaskOutcome::Canceled));
    }

    #[tokio::test]
    async fn done_end_turn_emits_no_terminal() {
        // A normal end_turn must NOT emit a terminal event — the producer maps the
        // clean stream end to Completed.
        let be = FakeBackend::new(vec![
            Ok(Update::Text("done".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ]);
        let st = FakeStore::default();
        let pol = AutoApprove;
        let (t, s) = ids();
        let evs: Vec<Event> = Translator::new()
            .run(&be, &st, &pol, &t, &s, vec![])
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(evs.iter().all(|e| e.kind() != &EventKind::Terminal));
    }

    /// Cover the FakeBackend::cancel and FakeStore::put/session_for stubs so
    /// llvm-cov doesn't mark those async-fn stubs as missed lines.
    #[tokio::test]
    async fn fake_helpers_cancel_and_store_stubs_covered() {
        let be = FakeBackend::new(vec![]);
        be.cancel(&SessionId::parse("s").unwrap()).await.unwrap();
        let st = FakeStore::default();
        let t = TaskId::parse("t").unwrap();
        let s = SessionId::parse("s").unwrap();
        st.put(&t, &s).await.unwrap();
        assert!(st.session_for(&t).await.unwrap().is_none());
    }

    /// Cover FakeStore::set_peer_task / peer_task_for / request_cancel / cancel_requested
    /// stubs that are exercised by delegation-path tests but not by translator unit tests.
    #[tokio::test]
    async fn fake_store_peer_task_and_cancel_stubs_covered() {
        use crate::domain::PeerTaskId;
        let st = FakeStore::default();
        let t = TaskId::parse("t").unwrap();
        let peer = PeerTaskId("peer-1".into());
        // peer_task_for before setting returns None.
        assert!(st.peer_task_for(&t).await.unwrap().is_none());
        // set then retrieve.
        st.set_peer_task(&t, &peer).await.unwrap();
        assert_eq!(st.peer_task_for(&t).await.unwrap().unwrap().0, "peer-1");
        // cancel_requested before request returns false.
        assert!(!st.cancel_requested(&t).await.unwrap());
        // request_cancel then check.
        st.request_cancel(&t).await.unwrap();
        assert!(st.cancel_requested(&t).await.unwrap());
    }
}

#[cfg(test)]
mod v26ev {
    use super::*;
    #[test]
    fn event_source_default_none_and_with_source() {
        assert_eq!(Event::status("x").source(), None);
        assert_eq!(
            Event::status("x").with_source("kiro").source(),
            Some("kiro")
        );
    }
    #[test]
    fn terminal_event_carries_outcome() {
        let e = Event::terminal(TaskOutcome::Completed);
        assert_eq!(e.kind(), &EventKind::Terminal);
        assert_eq!(e.outcome(), Some(TaskOutcome::Completed));
    }
    #[test]
    fn outcome_variants() {
        for o in [
            TaskOutcome::Completed,
            TaskOutcome::Failed,
            TaskOutcome::Canceled,
        ] {
            assert_eq!(Event::terminal(o).outcome(), Some(o));
        }
    }
    #[test]
    fn event_clone_and_debug_derive_paths() {
        // Exercise Clone + Debug derives on Event, EventKind, TaskOutcome.
        let s = Event::status("hello");
        let s2 = s.clone();
        assert_eq!(s2.text(), "hello");
        assert_eq!(s2.source(), None);
        assert_eq!(s2.outcome(), None);
        let a = Event::artifact("bye");
        let a2 = a.clone();
        assert_eq!(a2.kind(), &EventKind::Artifact);
        let t = Event::terminal(TaskOutcome::Failed);
        let t2 = t.clone();
        assert_eq!(t2.kind(), &EventKind::Terminal);
        assert_eq!(t2.outcome(), Some(TaskOutcome::Failed));
        // Debug should not panic.
        let _ = format!("{:?}", s2);
        let _ = format!("{:?}", a2);
        let _ = format!("{:?}", t2);
        let _ = format!("{:?}", EventKind::Terminal);
        let _ = format!("{:?}", EventKind::Status);
        let _ = format!("{:?}", EventKind::Artifact);
        let _ = format!("{:?}", TaskOutcome::Completed);
        let _ = format!("{:?}", TaskOutcome::Failed);
        let _ = format!("{:?}", TaskOutcome::Canceled);
    }
    #[test]
    fn event_kind_terminal_eq() {
        assert_eq!(EventKind::Terminal, EventKind::Terminal);
        assert_ne!(EventKind::Terminal, EventKind::Status);
        assert_ne!(EventKind::Terminal, EventKind::Artifact);
    }
    #[test]
    fn status_and_artifact_ctors_have_no_source_or_outcome() {
        // Explicitly verify the new fields on the existing constructors.
        let s = Event::status(String::from("owned"));
        assert_eq!(s.kind(), &EventKind::Status);
        assert_eq!(s.text(), "owned");
        assert_eq!(s.source(), None);
        assert_eq!(s.outcome(), None);
        let a = Event::artifact(String::from("result"));
        assert_eq!(a.kind(), &EventKind::Artifact);
        assert_eq!(a.text(), "result");
        assert_eq!(a.source(), None);
        assert_eq!(a.outcome(), None);
    }
    #[test]
    fn event_drop_with_some_source_exercises_drop_glue() {
        // Create and drop Events with Some(source) to exercise the Drop impl for Option<String>.
        {
            let e = Event::status("text").with_source(String::from("agent-1"));
            assert_eq!(e.source(), Some("agent-1"));
            // e is dropped here, exercising Drop for Option<String>
        }
        {
            let e = Event::artifact("result").with_source(String::from("agent-2"));
            assert_eq!(e.source(), Some("agent-2"));
        }
        {
            let e = Event::terminal(TaskOutcome::Canceled).with_source(String::from("agent-3"));
            assert_eq!(e.source(), Some("agent-3"));
            assert_eq!(e.outcome(), Some(TaskOutcome::Canceled));
        }
    }
}
