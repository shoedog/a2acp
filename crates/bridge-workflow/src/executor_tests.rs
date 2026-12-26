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
    AgentBackend, AgentRegistry, BackendResourceFlightV1, BackendStream, BoundEntryUseV1, Lease,
    Resolved, Update,
};
use bridge_core::resource_flight::{BoundedRecoveryReasonV1, ResourceFlightIdV1};
use bridge_core::retained_resource_flight::{
    InMemoryResourceFlightJournal, NoopResourceFlightResultPublisher, ResourceActionIntentV1,
    ResourceFlightKeyV1, ResourceFlightOwnerV1, ResourceFlightRegistryV1, RetainedResourceFlight,
    RetainedResourceFlightConfigV1,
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
    async fn prompt(&self, _s: &SessionId, parts: Vec<Part>) -> Result<BackendStream, BridgeError> {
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
            bridge_core::attempt_activity::AttemptTelemetrySinkFactory::new("workflow-commentary"),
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
            bridge_core::orch::OrchEventKind::Progress { progress } => progress.diagnostic_event(),
            _ => None,
        })
        .collect();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0].transition().status(), PhaseStatus::Started);
    assert_eq!(diagnostics[1].transition().status(), PhaseStatus::Completed);
}

#[tokio::test]
async fn renders_body_as_input_and_task_tokens() {
    let body =
        "# T\n\n## Description\nBuild it.\n\n## Acceptance Criteria\n- Works\n\n## Files\n- a.rs\n";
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
    let input = "---\ntask-type: implement\n---\n# T\n\n## Description\nBuild it.\n".to_string();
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
            >::new()))),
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
        self.rec
            .dispatches
            .lock()
            .unwrap()
            .push((session.as_str().into(), prompt.clone(), config));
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
        resolve_turn_liveness_v1, TurnLivenessRequestV1, TurnLivenessTracker, TurnLivenessValueV1,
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
    exercise_preflight_fault_with_cleanup(fault, Ok(BackendCleanupDispositionV1::Complete)).await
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
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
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
                240, 166, 40, 223, 12, 152, 188, 43, 168, 170, 32, 54, 148, 141, 7, 139, 161, 32,
                99, 48, 12, 190, 101, 74, 8, 154, 227, 100, 66, 158, 235, 190,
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
        async fn start_usage_attempt_v1(&self, row: &UsageAttemptV1) -> Result<(), BridgeError> {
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
                    refusal: Box::new(BudgetRefusalV1::new(BudgetRefusalReasonV1::LimitExceeded)),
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

    fn monotonic_clock(&self) -> Option<Arc<dyn bridge_core::attempt_activity::MonotonicClock>> {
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
            let node =
                PolicyNodeRefV1::from_node_id(u32::try_from(ordinal).unwrap(), node.id.as_str());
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
            == WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::NodeFailure)),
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
    assert_frozen_post_recording_fault_settles_once(PostRecordingExitFaultForTest::Encode, 1).await;
}

#[tokio::test]
async fn an_invariant_error_settles_every_recorded_checkout_before_yielding() {
    assert_frozen_post_recording_fault_settles_once(PostRecordingExitFaultForTest::Invariant, 2)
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
            == WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::NodeFailure)),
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
            == WorkflowCheckoutOutcomeV1::NotHealthy(CheckoutPreservationReasonV1::Cancellation)),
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
    use NodePrimaryDispositionV1::{CanceledPolicy, CanceledWorkflow, Failed, NotStartedPolicy};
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
            post_recording_exit_fault: Some(PostRecordingExitFaultForTest::SchedulerArmed(false)),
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
        let mut barrier = ready(1)
            .then(|| Box::pin(async { PolicyTriggerBarrierResultV1::PrimaryFailed }) as BarrierFut);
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
            HarvestAuditBundleV1, HarvestAuditCommit, HarvestAuditStore, HarvestAuditStoreError,
            HarvestRawRecordV1, HarvestSanitizationDecisionV1,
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
            HarvestAuditBundleV1, HarvestAuditCommit, HarvestAuditStore, HarvestAuditStoreError,
            HarvestRawRecordV1, HarvestSanitizationDecisionV1,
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
                    if session.as_str().contains("-alpha-") || session.as_str().contains("-beta-") {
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
        let (backend, harness, task) = spawn_terminalization!(spec, CancellationToken::new(), 0);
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
    async fn external_root_cancel_during_empty_passive_barrier_marks_downstream_workflow_canceled()
    {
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
