use super::*;
use axum::http::{HeaderMap, HeaderValue};
use bridge_core::diagnostics::{
    DiagnosticFailureClass, DiagnosticPhase, DiagnosticRedactor, FailureDiagnostic,
    FailureDiagnosticInput, FailureDisposition,
};
use bridge_core::domain::RouteTarget;
use bridge_core::domain::{AgentEntry, AgentKind, RegistrySnapshot, SessionSpec};
use bridge_core::domain::{
    AuthContext, PeerTaskId, PendingRequest, PermissionDecision, PermissionRequest, SessionContext,
};
use bridge_core::error::BridgeError;
use bridge_core::ids::{AgentId, CallerId};
use bridge_core::orch::UsageSnapshot;
use bridge_core::ports::*;
use bridge_core::ports::{Delegation, DelegationPort, DelegationStream};
use bridge_core::translator::Event;
use bridge_core::workflow_history::WorkflowHistoryStore;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use tokio::sync::oneshot;
use tower::ServiceExt;

#[tokio::test]
async fn sse_exposure_independently_blocks_prompt_open_rejection() {
    use bridge_core::{fallback_runtime::FrozenFallbackInvocationV1, routing::*};
    let dir = std::env::temp_dir().canonicalize().unwrap();
    let candidate = |agent: &str| FallbackCandidateV1 {
        agent: AgentId::parse(agent).unwrap(),
        model: "model".into(),
        posture: CandidatePostureV1 {
            kind: "acp".into(),
            cmd: Some("fake".into()),
            cwd: dir.display().to_string(),
            session_cwd: dir.display().to_string(),
            ..Default::default()
        },
    };
    let chain = FrozenFallbackChainV1 {
        id: "capacity".into(),
        source: candidate("source"),
        causes: [FallbackCauseV1::QuotaExhausted].into(),
        steps: vec![candidate("target")],
    };
    let backend = WarmErrorBackend {
        error: BridgeError::AgentFailure {
            diagnostic: Box::new(
                serde_json::from_value(json!({
                    "schema_version":1, "failed_phase":"prompt_start", "class":"quota_exhausted",
                    "disposition":"fatal", "code":"test.rejected", "summary":"original rejection",
                    "causes":[], "stderr_observed":false, "stderr_line_count":0,
                    "prompt_may_have_been_accepted":false
                }))
                .unwrap(),
            ),
        },
        prompt_open: true,
        releases: AtomicUsize::new(0),
        release_gate: Mutex::new(None),
        release_completed: Default::default(),
        cancels: AtomicUsize::new(0),
        cancel_completed: Default::default(),
    };
    let session = SessionId::parse("source").unwrap();
    let task = TaskId::parse("task").unwrap();
    let store = FakeStore::default();
    let mut events = Translator::new().run(
        &backend,
        &store,
        &AutoApprove,
        &task,
        &session,
        vec![Part {
            text: "input".into(),
        }],
    );
    // A real prompt-open rejection supplies affirmative replay evidence, independent
    // of source stream/text/activity guards. Checked cleanup is real as well.
    let failure = events
        .next()
        .await
        .unwrap()
        .unwrap_err()
        .with_checked_cleanup(backend.release_session_checked(&session).await);
    assert!(events.next().await.is_none());
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut output = ServedEventOutput {
        tx: Some(tx),
        ..Default::default()
    };
    output.forward(Event::status("source status only")).await;
    assert_eq!(
        rx.recv().await.unwrap().unwrap().text(),
        "source status only"
    );
    assert!(
        rx.is_empty(),
        "draining the outgoing channel cannot erase exposure"
    );
    let mut fanout_output = ServedEventOutput {
        tx: output.tx.clone(),
        unary_leg: true,
        streaming_leg: true,
        ..Default::default()
    };
    fanout_output
        .forward(Event::status("local fanout status only"))
        .await;
    assert_eq!(
        rx.recv().await.unwrap().unwrap().text(),
        "local fanout status only"
    );
    assert!(rx.is_empty());
    let fresh = ServedEventOutput {
        tx: output.tx.clone(),
        unary_leg: true,
        streaming_leg: true,
        ..Default::default()
    };
    for (tested, exposed) in [(&output, true), (&fanout_output, true), (&fresh, false)] {
        let run =
            FrozenFallbackInvocationV1::freeze(vec![chain.clone()], chain.source.clone()).unwrap();
        let prepared = AtomicUsize::new(0);
        let result = tested.transition(run, failure.clone(), false, |next| {
            prepared.fetch_add(1, Ordering::SeqCst);
            Ok(next.clone())
        });
        assert_eq!(
            result.is_ok(),
            !exposed,
            "exposure is an independent barrier"
        );
        assert_eq!(prepared.load(Ordering::SeqCst), usize::from(!exposed));
        if let Err(retained) = result {
            assert_eq!(retained, failure);
        }
    }
}

enum FanoutDisconnectCase {
    QueuedDriver,
    AfterExposure,
    PeerCompletesDuringCancel,
    Connected,
}

struct CompletingFanoutPeer(Mutex<Option<oneshot::Receiver<()>>>, Arc<AtomicBool>);

#[async_trait::async_trait]
impl DelegationPort for CompletingFanoutPeer {
    async fn delegate(
        &self,
        _: &AuthContext,
        _: &TaskId,
        _: Vec<Part>,
    ) -> Result<Delegation, BridgeError> {
        let finish = self.0.lock().unwrap().take().unwrap();
        let ended = self.1.clone();
        let (hold, peer_task) = tokio::sync::watch::channel(Some(PeerTaskId("peer".into())));
        Ok(Delegation {
            peer_task,
            events: Box::pin(async_stream::stream! {
                let _hold = hold;
                yield Ok(Event::status("peer ready"));
                finish.await.unwrap();
                ended.store(true, Ordering::SeqCst);
            }),
        })
    }
    async fn cancel(&self, _: &PeerTaskId) -> Result<(), BridgeError> {
        Ok(())
    }
}

/// Drive the real fallback producer explicitly so the lock/disconnect ordering
/// is fixed by polls, rather than scheduler timing or sleeps.
async fn check_fallback_fanout_disconnect(case: FanoutDisconnectCase) {
    use bridge_core::{fallback_runtime::FrozenFallbackInvocationV1, routing::*};
    let contended = matches!(case, FanoutDisconnectCase::QueuedDriver);
    let late = matches!(case, FanoutDisconnectCase::PeerCompletesDuringCancel);
    let connected = matches!(case, FanoutDisconnectCase::Connected);
    let backend = FakeBackend::new();
    let mut entry = bare_entry("source");
    entry.model = Some("model".into());
    let cwd = std::env::temp_dir().canonicalize().unwrap();
    entry.cwd = Some(cwd.display().to_string());
    let source = FallbackCandidateV1 {
        agent: entry.id.clone(),
        model: "model".into(),
        posture: CandidatePostureV1 {
            kind: "acp".into(),
            cmd: entry.cmd.clone(),
            cwd: cwd.display().to_string(),
            session_cwd: cwd.display().to_string(),
            mcp_delivery: "acp".into(),
            ..Default::default()
        },
    };
    let chain = FrozenFallbackChainV1 {
        id: "capacity".into(),
        source: source.clone(),
        causes: [FallbackCauseV1::QuotaExhausted].into(),
        steps: vec![FallbackCandidateV1 {
            agent: AgentId::parse("target").unwrap(),
            ..source.clone()
        }],
    };
    let spawn_backend = backend.clone();
    let registry = Arc::new(
        bridge_registry::registry::Registry::new(
            RegistrySnapshot {
                default: entry.id.clone(),
                entries: vec![entry],
                allowed_cmds: vec!["fake".into()],
                billing_identities: vec![],
            },
            Arc::new(move |_| {
                let backend = spawn_backend.clone();
                Box::pin(async move { Ok(backend as Arc<dyn AgentBackend>) })
            }),
        )
        .unwrap(),
    );
    let ledger = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let coordinator = Arc::new(
        Arc::try_unwrap(test_coordinator(
            registry,
            Arc::new(FakeStore::default()),
            Arc::new(AutoApprove),
        ))
        .unwrap_or_else(|_| panic!("fresh coordinator"))
        .with_workflow_history(Ok(ledger.clone()))
        .with_mcp_fallback(vec![chain.clone()]),
    );
    let peer = FakeDelegation::idle(vec![Ok(Event::status("peer ready"))], Some("peer"));
    let (finish, wait) = oneshot::channel();
    let ended = Arc::new(AtomicBool::new(false));
    let delegation: Arc<dyn DelegationPort> = if late || connected {
        Arc::new(CompletingFanoutPeer(Mutex::new(Some(wait)), ended.clone()))
    } else {
        peer.clone()
    };
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator,
        Arc::new(FanoutSkillRoute),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        delegation,
        "source",
    ));
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
    let history = srv
        .coordinator()
        .admit_direct_attempt(
            identity.clone(),
            bridge_core::workflow_history::ExecutionSurface::Other,
            "a2a_stream",
            "test".into(),
            false,
        )
        .await
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(SVC_PARAM_VERSION, HeaderValue::from_static("1.0"));
    let routed = srv
        .gate(
            &headers,
            &json!({
                "taskId": task.as_str(),
                "message": { "text": "go", "metadata": { "a2a-bridge.skill": "fan-out" } }
            }),
        )
        .unwrap();
    let routing = FrozenFallbackInvocationV1::freeze(vec![chain], source).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let mut producer = Box::pin(fallback_fanout(
        srv.clone(),
        Value::Null,
        routed,
        identity.clone(),
        Some(history),
        routing,
        Some(tx),
    ));
    let mut held = if contended {
        Some(srv.bindings().lock().await)
    } else {
        None
    };
    // This poll queues the driver behind held bindings, or completes it
    // and parks on the peer; all setup doubles complete synchronously.
    assert!(futures::poll!(&mut producer).is_pending());
    assert_eq!(backend.prompted.load(Ordering::SeqCst), !contended);
    let mut exposed = Vec::new();
    while let Ok(event) = rx.try_recv() {
        exposed.push(event.unwrap());
    }
    assert!(exposed.iter().any(|event| event.text() == "peer ready"));
    assert!(exposed.iter().all(|event| event.outcome().is_none()));
    if !contended {
        assert!(exposed.iter().any(|event| event.text() == "PONG"));
    }
    if late {
        held = Some(srv.bindings().lock().await);
    }
    if !connected {
        rx.close();
    }
    if contended || late {
        // Queue disconnect cancellation before releasing the contested lock.
        assert!(futures::poll!(&mut producer).is_pending());
    }
    if late || connected {
        finish.send(()).unwrap();
        if late {
            // Drain peer completion and the collector while cancellation is
            // still blocked. All events are ready; explicit polls fix the order.
            assert!(futures::poll!(&mut producer).is_pending());
            assert!(ended.load(Ordering::SeqCst));
            assert!(futures::poll!(&mut producer).is_pending());
            assert!(!srv.store.cancel_requested(&task).await.unwrap());
        }
    }
    drop(held);
    let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(producer, async {
            let _unrelated = srv.bindings().lock().await;
        })
    })
    .await
    .expect("disconnect must finish the producer and unblock unrelated bindings users");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(srv.store.cancel_requested(&task).await.unwrap(), !connected);
    assert_eq!(
        peer.cancels().lock().unwrap().len(),
        usize::from(!late && !connected)
    );
    if connected {
        let mut terminals = Vec::new();
        while let Some(event) = rx.recv().await {
            terminals.extend(event.unwrap().outcome());
        }
        assert_eq!(terminals, vec![TaskOutcome::Completed]);
    }
    assert!(srv.fallback_cancels.lock().unwrap().is_empty());
    assert_eq!(backend.prompted.load(Ordering::SeqCst), !contended);
    let rows = ledger.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(rows.len(), 1, "one aggregate terminal");
    assert_eq!(rows[0].reservation.identity, identity);
    let expected = if connected { "completed" } else { "canceled" };
    assert_eq!(rows[0].terminal.outcome, expected);
    assert_eq!(rows[0].terminal.terminal_reason, expected);
    let (_, status) = attempt_status_response(srv, identity.attempt_id.as_str()).await;
    assert_eq!(status["result"]["attempt"]["terminal"]["outcome"], expected);
}

#[tokio::test]
async fn fallback_fanout_disconnect_with_queued_bindings_driver() {
    check_fallback_fanout_disconnect(FanoutDisconnectCase::QueuedDriver).await;
}

#[tokio::test]
async fn fallback_fanout_disconnect_after_exposure_records_canceled_terminal() {
    check_fallback_fanout_disconnect(FanoutDisconnectCase::AfterExposure).await;
}

#[tokio::test]
async fn fallback_fanout_disconnect_beats_peer_completion_while_cancel_waits() {
    check_fallback_fanout_disconnect(FanoutDisconnectCase::PeerCompletesDuringCancel).await;
    check_fallback_fanout_disconnect(FanoutDisconnectCase::Connected).await;
}

// ---- inline fakes ----

/// No-op registry lease (the in-test registry tracks nothing).
struct NoopLease;
impl Lease for NoopLease {}

/// A minimal in-test `AgentRegistry`: maps agent ids to `(entry, backend)`.
/// `resolve` returns `UnknownAgent` for an absent id (so the unknown-agent
/// path is exercised without a panic). Used in place of the single `backend`.
struct FakeRegistry {
    default: AgentId,
    entries: std::collections::HashMap<String, AgentEntry>,
    backends: std::collections::HashMap<String, Arc<dyn AgentBackend>>,
    observed: Mutex<Vec<Arc<dyn DiagnosticObserver>>>,
}

impl FakeRegistry {
    /// A single-agent registry mapping `id` → `backend` with a bare entry (no
    /// model/effort/mode). Mirrors the legacy single-backend wiring.
    fn single(id: &str, backend: Arc<dyn AgentBackend>) -> Arc<Self> {
        Self::with_entries(id, vec![(bare_entry(id), backend)])
    }

    /// A multi-agent registry. `default` is the first entry's id. Each tuple
    /// supplies the entry config (so `configure_session` receives base config)
    /// and the backend resolved for that id.
    fn with_entries(default: &str, agents: Vec<(AgentEntry, Arc<dyn AgentBackend>)>) -> Arc<Self> {
        let mut entries = std::collections::HashMap::new();
        let mut backends = std::collections::HashMap::new();
        for (entry, backend) in agents {
            let key = entry.id.as_str().to_owned();
            entries.insert(key.clone(), entry);
            backends.insert(key, backend);
        }
        Arc::new(Self {
            default: AgentId::parse(default).unwrap(),
            entries,
            backends,
            observed: Mutex::new(Vec::new()),
        })
    }

    fn observed(&self) -> Vec<Arc<dyn DiagnosticObserver>> {
        self.observed.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl AgentRegistry for FakeRegistry {
    async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
        let key = id.as_str();
        match (self.entries.get(key), self.backends.get(key)) {
            (Some(entry), Some(backend)) => Ok(Resolved {
                entry: Arc::new(entry.clone()),
                backend: backend.clone(),
                lease: Box::new(NoopLease),
            }),
            _ => Err(BridgeError::UnknownAgent { id: key.to_owned() }),
        }
    }
    async fn resolve_observed(
        &self,
        id: &AgentId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<Resolved, BridgeError> {
        self.observed.lock().unwrap().push(observer);
        self.resolve(id).await
    }
    fn default_id(&self) -> AgentId {
        self.default.clone()
    }
    async fn apply(&self, _snap: RegistrySnapshot) -> Result<(), BridgeError> {
        Ok(())
    }
    fn list(&self) -> Vec<AgentId> {
        self.entries
            .keys()
            .map(|k| AgentId::parse(k).unwrap())
            .collect()
    }
}

/// An `AgentEntry` with the given id and no model/effort/mode defaults.
fn bare_entry(id: &str) -> AgentEntry {
    AgentEntry {
        id: AgentId::parse(id).unwrap(),
        cmd: Some("fake".into()),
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

/// Delegation double. Yields a scripted set of events; exposes a preset
/// `peer_task` watch; records every `cancel(peer_id)` call. In "idle" mode it
/// yields its scripted events then hangs forever (a peer stream that never
/// completes), and its `peer_task` starts `None` and flips to `Some` after the
/// first event if `peer_after_first` is set.
struct FakeDelegation {
    events: Mutex<Option<Vec<Result<Event, BridgeError>>>>,
    peer_initial: Option<PeerTaskId>,
    /// If set, peer id becomes Some(this) only after the first event is emitted.
    peer_after_first: Option<PeerTaskId>,
    idle: bool,
    /// If set, the peer id is sent from INSIDE the events stream as the first
    /// frame is yielded (models the real client capturing the id lazily as
    /// frames are consumed/drained, rather than on an independent timer).
    peer_on_drain: Option<PeerTaskId>,
    cancels: Arc<Mutex<Vec<String>>>,
}

impl FakeDelegation {
    fn new(events: Vec<Result<Event, BridgeError>>, peer: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Some(events)),
            peer_initial: peer.map(|p| PeerTaskId(p.into())),
            peer_after_first: None,
            idle: false,
            peer_on_drain: None,
            cancels: Arc::new(Mutex::new(Vec::new())),
        })
    }
    fn idle(events: Vec<Result<Event, BridgeError>>, peer: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Some(events)),
            peer_initial: peer.map(|p| PeerTaskId(p.into())),
            peer_after_first: None,
            idle: true,
            peer_on_drain: None,
            cancels: Arc::new(Mutex::new(Vec::new())),
        })
    }
    /// Late-binding peer id: starts None, becomes Some(peer) after the first event.
    fn late_peer(events: Vec<Result<Event, BridgeError>>, peer: &str) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Some(events)),
            peer_initial: None,
            peer_after_first: Some(PeerTaskId(peer.into())),
            idle: false,
            peer_on_drain: None,
            cancels: Arc::new(Mutex::new(Vec::new())),
        })
    }
    /// IDLE peer stream (yields its events then hangs forever) whose peer id
    /// binds LATE: starts None, becomes Some(peer) ~15ms after delegate runs.
    /// Models a still-running peer whose id is not yet known at cancel time.
    fn idle_late_peer(events: Vec<Result<Event, BridgeError>>, peer: &str) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Some(events)),
            peer_initial: None,
            peer_after_first: Some(PeerTaskId(peer.into())),
            idle: true,
            peer_on_drain: None,
            cancels: Arc::new(Mutex::new(Vec::new())),
        })
    }
    /// Peer id captured lazily as frames are consumed: starts None and becomes
    /// Some(peer) from inside the events stream when the first frame is drained.
    fn late_peer_on_drain(events: Vec<Result<Event, BridgeError>>, peer: &str) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Some(events)),
            peer_initial: None,
            peer_after_first: None,
            idle: false,
            peer_on_drain: Some(PeerTaskId(peer.into())),
            cancels: Arc::new(Mutex::new(Vec::new())),
        })
    }
    fn cancels(&self) -> Arc<Mutex<Vec<String>>> {
        self.cancels.clone()
    }
}

#[async_trait::async_trait]
impl DelegationPort for FakeDelegation {
    async fn delegate(
        &self,
        _auth: &AuthContext,
        _local: &TaskId,
        _parts: Vec<Part>,
    ) -> Result<Delegation, BridgeError> {
        let scripted = self.events.lock().unwrap().take().unwrap_or_default();
        let (peer_tx, peer_rx) =
            tokio::sync::watch::channel::<Option<PeerTaskId>>(self.peer_initial.clone());
        let idle = self.idle;
        let after_first = self.peer_after_first.clone();
        let on_drain = self.peer_on_drain.clone();

        // Drive the late peer-id update from an INDEPENDENT task (mirrors the
        // real outbound client, whose background reader updates the watch
        // regardless of whether the caller is still consuming events). This is
        // what makes the early-cancel latch observable even after the
        // supervisor stops polling the event stream (case c).
        if let Some(p) = after_first {
            let tx = peer_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                let _ = tx.send(Some(p));
            });
        }

        // Keep peer_tx alive for the lifetime of the stream so the watch
        // channel stays open while the peer is in flight.
        let events: DelegationStream = Box::pin(async_stream::stream! {
            let _hold = peer_tx;
            let mut first = true;
            for ev in scripted {
                // Capture the peer id lazily as the first frame is consumed.
                if first {
                    if let Some(p) = on_drain.clone() {
                        let _ = _hold.send(Some(p));
                    }
                    first = false;
                }
                yield ev;
            }
            if idle {
                // Hang forever — an IDLE peer stream that never completes.
                futures::future::pending::<()>().await;
            }
        });
        Ok(Delegation {
            events,
            peer_task: peer_rx,
        })
    }
    async fn cancel(&self, peer_task: &PeerTaskId) -> Result<(), BridgeError> {
        self.cancels.lock().unwrap().push(peer_task.0.clone());
        Ok(())
    }
}

/// Backend that yields Text + Done and records whether prompt/cancel ran.
struct FakeBackend {
    prompted: AtomicBool,
    cancelled: AtomicBool,
}
impl FakeBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            prompted: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        })
    }
}
#[async_trait::async_trait]
impl AgentBackend for FakeBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        self.prompted.store(true, Ordering::SeqCst);
        let updates = vec![
            Ok(Update::Text("PONG".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ];
        Ok(Box::pin(tokio_stream::iter(updates)))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        self.cancelled.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Provider-free v1 producer used to prove that the real unary router
/// threads the admitted attempt's telemetry ports into the backend prompt.
struct UnaryEvidenceBackend {
    saw_binding: AtomicBool,
    emit_evidence: bool,
}

impl UnaryEvidenceBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            saw_binding: AtomicBool::new(false),
            emit_evidence: true,
        })
    }

    fn without_evidence() -> Arc<Self> {
        Arc::new(Self {
            saw_binding: AtomicBool::new(false),
            emit_evidence: false,
        })
    }
}

#[async_trait::async_trait]
impl AgentBackend for UnaryEvidenceBackend {
    async fn prompt(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        panic!("direct unary must use prompt_with_observers")
    }

    async fn prompt_with_observers(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        if let Some(binding) = observers.terminal_evidence.binding() {
            self.saw_binding.store(true, Ordering::SeqCst);
            assert!(binding.validate(), "generated binding must be valid");
            if self.emit_evidence {
                let acceptance = observers.terminal_evidence.accept(
                    bridge_core::terminal_evidence::TurnEvidenceEnvelope {
                        version: bridge_core::terminal_evidence::TURN_EVIDENCE_VERSION.into(),
                        generation: binding.generation,
                        session_id: binding.session_id,
                        turn_id: binding.turn_id,
                        attempt_id: binding.attempt_id,
                        marker_nonce: binding.marker_nonce,
                        native_turn_id: "native-unary-1".into(),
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
        }
        let _ = observers.activity.record(
            bridge_core::attempt_activity::AttemptPhase::Provider,
            bridge_core::attempt_activity::ActivityReason::MessageDelta,
            7,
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

    fn terminal_evidence_capability(&self) -> bridge_core::terminal_evidence::EvidenceCapability {
        bridge_core::terminal_evidence::EvidenceCapability::V1
    }

    fn bridge_owned_acp_child_liveness(&self) -> bridge_core::terminal_evidence::AcpChildLiveness {
        bridge_core::terminal_evidence::AcpChildLiveness::Exited
    }
}

/// Provider-free source-delta producer used to prove that the real unary
/// collector does not reinterpret translated delivery events as progress.
struct UnaryProgressBackend {
    deltas: Vec<String>,
    replay_last_advance: bool,
}

#[async_trait::async_trait]
impl AgentBackend for UnaryProgressBackend {
    async fn prompt(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        panic!("direct unary must use prompt_with_observers")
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
            advance =
                advance.saturating_add(u64::try_from(delta.chars().count()).unwrap_or(u64::MAX));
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

/// Backend whose turn ends with `Update::Done{stop_reason:STOP_REASON_CANCELLED}` (the
/// ACP wire string for a user-cancelled turn). Used to prove the local producer
/// reports `Canceled` (not `Completed`).
struct CancelledBackend;
#[async_trait::async_trait]
impl AgentBackend for CancelledBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let updates = vec![
            Ok(Update::Text("PARTIAL".into())),
            Ok(Update::Done {
                stop_reason: STOP_REASON_CANCELLED.into(),
                prefix_attestation: Default::default(),
            }),
        ];
        Ok(Box::pin(tokio_stream::iter(updates)))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

struct MultiChunkBackend {
    deltas: Vec<String>,
    stop_reason: String,
}
impl MultiChunkBackend {
    fn new(deltas: Vec<&str>, stop_reason: &str) -> Arc<Self> {
        Arc::new(Self {
            deltas: deltas.into_iter().map(str::to_owned).collect(),
            stop_reason: stop_reason.to_owned(),
        })
    }
}
#[async_trait::async_trait]
impl AgentBackend for MultiChunkBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let mut updates: Vec<Result<Update, BridgeError>> = self
            .deltas
            .iter()
            .map(|delta| Ok(Update::Text(delta.clone())))
            .collect();
        updates.push(Ok(Update::Done {
            stop_reason: self.stop_reason.clone(),
            prefix_attestation: Default::default(),
        }));
        Ok(Box::pin(tokio_stream::iter(updates)))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

struct NoDoneBackend {
    deltas: Vec<String>,
}
impl NoDoneBackend {
    fn new(deltas: Vec<&str>) -> Arc<Self> {
        Arc::new(Self {
            deltas: deltas.into_iter().map(str::to_owned).collect(),
        })
    }
}
#[async_trait::async_trait]
impl AgentBackend for NoDoneBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let updates: Vec<Result<Update, BridgeError>> = self
            .deltas
            .iter()
            .map(|delta| Ok(Update::Text(delta.clone())))
            .collect();
        Ok(Box::pin(tokio_stream::iter(updates)))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

/// Backend that panics if prompt is ever called — proves gating short-circuits.
struct PanicBackend;
#[async_trait::async_trait]
impl AgentBackend for PanicBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        panic!("backend.prompt must not be called when a gate rejects");
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

#[derive(Default)]
struct FakeStore {
    map: Mutex<std::collections::HashMap<String, String>>,
    peer_tasks: Mutex<std::collections::HashMap<String, PeerTaskId>>,
    cancels: Mutex<std::collections::HashSet<String>>,
    fanouts: Mutex<std::collections::HashSet<String>>,
}
#[async_trait::async_trait]
impl SessionStore for FakeStore {
    async fn put(&self, t: &TaskId, s: &SessionId) -> Result<(), BridgeError> {
        self.map
            .lock()
            .unwrap()
            .insert(t.as_str().into(), s.as_str().into());
        Ok(())
    }
    async fn session_for(&self, t: &TaskId) -> Result<Option<SessionId>, BridgeError> {
        let map = self.map.lock().unwrap();
        let session = map.get(t.as_str()).or_else(|| match t.as_str() {
            "task-1" => map
                .get(CORRELATED_TEST_EXECUTION)
                .or_else(|| map.values().next()),
            CORRELATED_TEST_EXECUTION => map.get("task-1"),
            _ => None,
        });
        Ok(session.map(|s| SessionId::parse(s.clone()).unwrap()))
    }
    async fn put_pending(&self, _t: &TaskId, _r: &PendingRequest) -> Result<(), BridgeError> {
        Ok(())
    }
    async fn take_pending(&self, _t: &TaskId) -> Result<Option<PendingRequest>, BridgeError> {
        Ok(None)
    }
    async fn set_peer_task(&self, t: &TaskId, peer: &PeerTaskId) -> Result<(), BridgeError> {
        self.peer_tasks
            .lock()
            .unwrap()
            .insert(t.as_str().into(), peer.clone());
        Ok(())
    }
    async fn peer_task_for(&self, t: &TaskId) -> Result<Option<PeerTaskId>, BridgeError> {
        let peers = self.peer_tasks.lock().unwrap();
        Ok(peers
            .get(t.as_str())
            .or_else(|| match t.as_str() {
                "task-1" => peers.get(CORRELATED_TEST_EXECUTION),
                CORRELATED_TEST_EXECUTION => peers.get("task-1"),
                _ => None,
            })
            .cloned())
    }
    async fn request_cancel(&self, t: &TaskId) -> Result<(), BridgeError> {
        let mut cancels = self.cancels.lock().unwrap();
        cancels.insert(t.as_str().into());
        if t.as_str() == "task-1" {
            cancels.insert(CORRELATED_TEST_EXECUTION.into());
        } else if t.as_str() == CORRELATED_TEST_EXECUTION {
            cancels.insert("task-1".into());
        }
        Ok(())
    }
    async fn cancel_requested(&self, t: &TaskId) -> Result<bool, BridgeError> {
        let cancels = self.cancels.lock().unwrap();
        Ok(cancels.contains(t.as_str())
            || (t.as_str() == "task-1" && cancels.contains(CORRELATED_TEST_EXECUTION))
            || (t.as_str() == CORRELATED_TEST_EXECUTION && cancels.contains("task-1")))
    }
    async fn set_fanout(&self, t: &TaskId) -> Result<(), BridgeError> {
        self.fanouts.lock().unwrap().insert(t.as_str().into());
        Ok(())
    }
    async fn is_fanout(&self, t: &TaskId) -> Result<bool, BridgeError> {
        let fanouts = self.fanouts.lock().unwrap();
        Ok(fanouts.contains(t.as_str())
            || (t.as_str() == "task-1" && fanouts.contains(CORRELATED_TEST_EXECUTION))
            || (t.as_str() == CORRELATED_TEST_EXECUTION && fanouts.contains("task-1")))
    }
}

struct ForceClearOnWarmPutStore {
    inner: FakeStore,
    sm: Arc<crate::session_manager::SessionManager>,
    ctx: ContextId,
    fired: AtomicBool,
}

impl ForceClearOnWarmPutStore {
    fn new(sm: Arc<crate::session_manager::SessionManager>, ctx: ContextId) -> Self {
        Self {
            inner: FakeStore::default(),
            sm,
            ctx,
            fired: AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl SessionStore for ForceClearOnWarmPutStore {
    async fn put(&self, t: &TaskId, s: &SessionId) -> Result<(), BridgeError> {
        self.inner.put(t, s).await?;
        if s.as_str().starts_with("ctx-")
            && self
                .fired
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            self.sm
                .reset_session(&self.ctx, crate::session_manager::ResetOpts { force: true })
                .await?;
        }
        Ok(())
    }

    async fn session_for(&self, t: &TaskId) -> Result<Option<SessionId>, BridgeError> {
        self.inner.session_for(t).await
    }

    async fn put_pending(&self, t: &TaskId, r: &PendingRequest) -> Result<(), BridgeError> {
        self.inner.put_pending(t, r).await
    }

    async fn take_pending(&self, t: &TaskId) -> Result<Option<PendingRequest>, BridgeError> {
        self.inner.take_pending(t).await
    }

    async fn set_peer_task(&self, t: &TaskId, peer: &PeerTaskId) -> Result<(), BridgeError> {
        self.inner.set_peer_task(t, peer).await
    }

    async fn peer_task_for(&self, t: &TaskId) -> Result<Option<PeerTaskId>, BridgeError> {
        self.inner.peer_task_for(t).await
    }

    async fn request_cancel(&self, t: &TaskId) -> Result<(), BridgeError> {
        self.inner.request_cancel(t).await
    }

    async fn cancel_requested(&self, t: &TaskId) -> Result<bool, BridgeError> {
        self.inner.cancel_requested(t).await
    }

    async fn set_fanout(&self, t: &TaskId) -> Result<(), BridgeError> {
        self.inner.set_fanout(t).await
    }

    async fn is_fanout(&self, t: &TaskId) -> Result<bool, BridgeError> {
        self.inner.is_fanout(t).await
    }
}

struct AutoApprove;
impl PolicyEngine for AutoApprove {
    fn decide(
        &self,
        _req: &PermissionRequest,
        _c: &SessionContext,
    ) -> Result<PermissionDecision, BridgeError> {
        Ok(PermissionDecision::Approve)
    }
}

struct AlwaysKiro;
impl RouteDecision for AlwaysKiro {
    fn route_before_default(&self, t: &TaskMeta) -> Result<Option<RouteTarget>, BridgeError> {
        self.route(t).map(Some)
    }

    fn route(&self, _t: &TaskMeta) -> Result<RouteTarget, BridgeError> {
        Ok(RouteTarget::Local(AgentId::parse("kiro")?))
    }
}

struct ProductionLikeDefaultRoute {
    registry: Arc<FakeRegistry>,
    default_lookups: Arc<AtomicUsize>,
}

impl RouteDecision for ProductionLikeDefaultRoute {
    fn route_before_default(&self, meta: &TaskMeta) -> Result<Option<RouteTarget>, BridgeError> {
        let target = match meta.skill.as_deref() {
            Some("delegate") => Some(RouteTarget::Delegate),
            Some("fan-out") => Some(RouteTarget::Fanout),
            _ => meta.agent.clone().map(RouteTarget::Local),
        };
        Ok(target)
    }

    fn route(&self, meta: &TaskMeta) -> Result<RouteTarget, BridgeError> {
        Ok(match self.route_before_default(meta)? {
            Some(target) => target,
            None => {
                self.default_lookups.fetch_add(1, Ordering::SeqCst);
                RouteTarget::Local(self.registry.default_id())
            }
        })
    }
}

#[test]
fn specialized_router_keeps_explicit_pre_default_override() {
    let backend = FakeBackend::new();
    let registry = FakeRegistry::single("kiro", backend);
    let default_lookups = Arc::new(AtomicUsize::new(0));
    let route = ProductionLikeDefaultRoute {
        registry,
        default_lookups: default_lookups.clone(),
    };
    let meta = TaskMeta {
        agent: Some(AgentId::parse("kiro").unwrap()),
        ..TaskMeta::default()
    };

    assert!(matches!(
        route.route_before_default(&meta).unwrap(),
        Some(RouteTarget::Local(agent)) if agent.as_str() == "kiro"
    ));
    assert_eq!(default_lookups.load(Ordering::SeqCst), 0);
}

/// Released one-method shape: the default defers this whole call.
struct CountingReleasedRoute {
    calls: Arc<AtomicUsize>,
}

impl RouteDecision for CountingReleasedRoute {
    fn route(&self, meta: &TaskMeta) -> Result<RouteTarget, BridgeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match meta.skill.as_deref() {
            Some("delegate") => Ok(RouteTarget::Delegate),
            Some("route-error") => Err(BridgeError::InvalidRequest {
                field: "released route",
            }),
            _ => Ok(RouteTarget::Local(AgentId::parse("kiro")?)),
        }
    }
}
/// Routes `skill=="delegate"` to `Delegate`, everything else to local kiro.
struct SkillRoute;
impl RouteDecision for SkillRoute {
    fn route_before_default(&self, t: &TaskMeta) -> Result<Option<RouteTarget>, BridgeError> {
        self.route(t).map(Some)
    }

    fn route(&self, t: &TaskMeta) -> Result<RouteTarget, BridgeError> {
        if t.skill.as_deref() == Some("delegate") {
            Ok(RouteTarget::Delegate)
        } else {
            Ok(RouteTarget::Local(AgentId::parse("kiro")?))
        }
    }
}

/// No-op delegation used by tests that never route to Delegate.
struct NoDelegation;
#[async_trait::async_trait]
impl DelegationPort for NoDelegation {
    async fn delegate(
        &self,
        _auth: &AuthContext,
        _local: &TaskId,
        _parts: Vec<Part>,
    ) -> Result<Delegation, BridgeError> {
        Err(BridgeError::UpstreamA2aError)
    }
    async fn delegate_observed(
        &self,
        _auth: &AuthContext,
        _local: &TaskId,
        _parts: Vec<Part>,
        _dispatched: bridge_core::ports::ProviderDispatchObserver,
    ) -> Result<Delegation, BridgeError> {
        // This fake represents a local refusal before any outbound request.
        Err(BridgeError::UpstreamA2aError)
    }
    async fn cancel(&self, _peer_task: &PeerTaskId) -> Result<(), BridgeError> {
        Ok(())
    }
}

struct AlwaysGrant;
impl AuthMiddleware for AlwaysGrant {
    fn authorize(&self, _req: &InboundRequest) -> Result<AuthContext, BridgeError> {
        Ok(AuthContext::new(CallerId::parse("anon").unwrap()))
    }
}

struct RejectAuth;
impl AuthMiddleware for RejectAuth {
    fn authorize(&self, _req: &InboundRequest) -> Result<AuthContext, BridgeError> {
        Err(BridgeError::AuthRequired {
            request_id: "auth-1".into(),
        })
    }
}

/// Test-support: compose a Coordinator over the given fakes with a fresh in-memory
/// task store and no executor/workflows/perm/batch (the common single-agent shape).
fn test_coordinator(
    registry: Arc<dyn AgentRegistry>,
    store: Arc<dyn SessionStore>,
    policy: Arc<dyn PolicyEngine>,
) -> Arc<bridge_coordinator::Coordinator> {
    let session_manager = Arc::new(crate::session_manager::SessionManager::new(
        registry.clone(),
        std::time::Duration::from_secs(60),
    ));
    let coordinator = bridge_coordinator::Coordinator::new(
        session_manager,
        None,
        Arc::new(std::collections::HashMap::new()),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        store,
        policy,
        registry,
        Arc::new(bridge_coordinator::clock::SystemClock),
        None,
        None,
        Arc::new(bridge_observ::NoopObserver),
        3,
    )
    .with_workflow_history(Ok(Arc::new(
        bridge_core::workflow_history::MemoryWorkflowHistoryStore::new(),
    )));
    Arc::new(coordinator)
}

/// Test-support: compose a Coordinator over a PRE-BUILT SessionManager (for tests
/// that build the SM first — e.g. a fake store that wraps it, or that observe the
/// SM handle after). Mirrors the old `.with_session_manager(sm)` shape; `perm`, when
/// present, is wired onto the Coordinator (session_status/permit read it there).
fn coordinator_with_sm(
    sm: Arc<crate::session_manager::SessionManager>,
    registry: Arc<dyn AgentRegistry>,
    store: Arc<dyn SessionStore>,
    policy: Arc<dyn PolicyEngine>,
    perm: Option<Arc<PermissionRegistry>>,
) -> Arc<bridge_coordinator::Coordinator> {
    coordinator_with_sm_observed(
        sm,
        registry,
        store,
        policy,
        perm,
        Arc::new(bridge_observ::NoopObserver),
    )
}

/// Test-support: [`coordinator_with_sm`] whose turn telemetry goes to `observer`.
fn coordinator_with_sm_observed(
    sm: Arc<crate::session_manager::SessionManager>,
    registry: Arc<dyn AgentRegistry>,
    store: Arc<dyn SessionStore>,
    policy: Arc<dyn PolicyEngine>,
    perm: Option<Arc<PermissionRegistry>>,
    observer: Arc<dyn bridge_core::ports::Observer>,
) -> Arc<bridge_coordinator::Coordinator> {
    let coord = bridge_coordinator::Coordinator::new(
        sm,
        None,
        Arc::new(std::collections::HashMap::new()),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        store,
        policy,
        registry,
        Arc::new(bridge_coordinator::clock::SystemClock),
        None,
        None,
        observer,
        3,
    );
    let coord = coord.with_workflow_history(Ok(Arc::new(
        bridge_core::workflow_history::MemoryWorkflowHistoryStore::new(),
    )));
    match perm {
        Some(reg) => Arc::new(coord.with_permission_registry(reg)),
        None => Arc::new(coord),
    }
}

fn build(backend: Arc<dyn AgentBackend>, auth: Arc<dyn AuthMiddleware>) -> Arc<InboundServer> {
    let coord = test_coordinator(
        FakeRegistry::single("kiro", backend),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
    );
    Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(AlwaysKiro),
        auth,
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ))
}

#[derive(Default)]
struct InboundObserverBackend {
    prompts: Mutex<Vec<Arc<dyn DiagnosticObserver>>>,
}

#[async_trait::async_trait]
impl AgentBackend for InboundObserverBackend {
    async fn prompt(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        panic!("inbound owners must use prompt_with_observers")
    }

    async fn prompt_with_observers(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        assert!(observers.rich.is_none());
        self.prompts.lock().unwrap().push(observers.diagnostic);
        Ok(Box::pin(tokio_stream::iter(vec![
            Ok(Update::Text("observed".into())),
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

struct InboundObserverRegistry {
    backend: Arc<InboundObserverBackend>,
    resolutions: Mutex<Vec<Arc<dyn DiagnosticObserver>>>,
    fail_resolution: bool,
}

#[async_trait::async_trait]
impl AgentRegistry for InboundObserverRegistry {
    async fn resolve(&self, _id: &AgentId) -> Result<Resolved, BridgeError> {
        panic!("inbound owners must use resolve_observed")
    }

    async fn resolve_observed(
        &self,
        id: &AgentId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<Resolved, BridgeError> {
        self.resolutions.lock().unwrap().push(observer);
        if self.fail_resolution {
            return Err(BridgeError::UnknownAgent {
                id: id.as_str().to_string(),
            });
        }
        Ok(Resolved {
            entry: Arc::new(bare_entry(id.as_str())),
            backend: self.backend.clone(),
            lease: Box::new(NoopLease),
        })
    }

    fn default_id(&self) -> AgentId {
        AgentId::parse("kiro").unwrap()
    }

    async fn apply(&self, _snap: RegistrySnapshot) -> Result<(), BridgeError> {
        Ok(())
    }

    fn list(&self) -> Vec<AgentId> {
        vec![self.default_id()]
    }
}

fn build_observer_path_server(
    route: Arc<dyn RouteDecision>,
    delegation: Arc<dyn DelegationPort>,
    fail_resolution: bool,
) -> (
    Arc<InboundServer>,
    Arc<InboundObserverRegistry>,
    Arc<InboundObserverBackend>,
) {
    let backend = Arc::new(InboundObserverBackend::default());
    let registry = Arc::new(InboundObserverRegistry {
        backend: backend.clone(),
        resolutions: Mutex::new(Vec::new()),
        fail_resolution,
    });
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let coordinator = test_coordinator(registry.clone(), store, Arc::new(AutoApprove));
    let server = Arc::new(InboundServer::from_coordinator(
        coordinator,
        route,
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        delegation,
        "kiro",
    ));
    (server, registry, backend)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RecordedObsEvent {
    Start(bridge_core::ports::TurnContext),
    Finish {
        ctx: bridge_core::ports::TurnContext,
        outcome: bridge_core::ports::TurnOutcome,
    },
    UsageFinalized {
        ctx: bridge_core::ports::TurnContext,
        has_usage: bool,
        /// The finalized snapshot's `used` tokens, telling which snapshot it was.
        used: Option<u64>,
    },
}

#[derive(Default)]
struct RecordingObserver(std::sync::Mutex<Vec<RecordedObsEvent>>);

impl RecordingObserver {
    fn snapshot(&self) -> Vec<RecordedObsEvent> {
        self.0.lock().unwrap().clone()
    }
}

impl bridge_core::ports::Observer for RecordingObserver {
    fn record(&self, e: &bridge_core::ports::ObsEvent<'_>) {
        let mut out = self.0.lock().unwrap();
        match e {
            bridge_core::ports::ObsEvent::TurnStarted { ctx } => {
                out.push(RecordedObsEvent::Start((*ctx).clone()))
            }
            bridge_core::ports::ObsEvent::TurnFinished { ctx, outcome, .. } => {
                out.push(RecordedObsEvent::Finish {
                    ctx: (*ctx).clone(),
                    outcome: (*outcome).clone(),
                })
            }
            bridge_core::ports::ObsEvent::UsageFinalized { ctx, usage, .. } => {
                out.push(RecordedObsEvent::UsageFinalized {
                    ctx: (*ctx).clone(),
                    has_usage: usage.is_some(),
                    used: usage.and_then(|usage| usage.used),
                })
            }
            bridge_core::ports::ObsEvent::TaskStarted { .. }
            | bridge_core::ports::ObsEvent::TaskFinished { .. }
            | bridge_core::ports::ObsEvent::NodeStarted { .. }
            | bridge_core::ports::ObsEvent::NodeFinished { .. }
            | bridge_core::ports::ObsEvent::QueueChanged { .. } => {}
        }
    }
}

fn build_with_observer(
    backend: Arc<dyn AgentBackend>,
    auth: Arc<dyn AuthMiddleware>,
    observer: Arc<dyn bridge_core::ports::Observer>,
) -> Arc<InboundServer> {
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry: Arc<dyn AgentRegistry> = FakeRegistry::single("kiro", backend.clone());
    let coord = bridge_coordinator::Coordinator::new(
        Arc::new(crate::session_manager::SessionManager::new(
            registry.clone(),
            std::time::Duration::from_secs(60),
        )),
        None,
        Arc::new(std::collections::HashMap::new()),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        store,
        Arc::new(AutoApprove),
        registry,
        Arc::new(bridge_coordinator::clock::SystemClock),
        None,
        None,
        observer,
        3,
    );
    Arc::new(InboundServer::from_coordinator(
        Arc::new(coord),
        Arc::new(AlwaysKiro),
        auth,
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ))
}

/// Build a delegate-capable server, sharing the given store + delegation so
/// tests can inspect peer-task persistence and recorded cancels.
fn build_delegate(
    backend: Arc<dyn AgentBackend>,
    store: Arc<dyn SessionStore>,
    delegation: Arc<dyn DelegationPort>,
) -> Arc<InboundServer> {
    let coord = test_coordinator(
        FakeRegistry::single("kiro", backend),
        store,
        Arc::new(AutoApprove),
    );
    Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(SkillRoute),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        delegation,
        "kiro",
    ))
}

fn delegate_params() -> Value {
    json!({ "message": {
        "text": "go",
        "metadata": { "a2a-bridge.skill": "delegate" }
    }})
}

fn router(srv: Arc<InboundServer>) -> Router {
    srv.router()
}

const CORRELATED_TEST_EXECUTION: &str = "exec-11111111111111111111111111111111";

fn jsonrpc_body(method: &str, mut params: Value) -> axum::body::Body {
    if method == methods::CANCEL_TASK {
        if let Some(task) = params.get_mut("taskId") {
            if task.as_str() == Some("task-1") {
                *task = Value::String(CORRELATED_TEST_EXECUTION.to_owned());
            }
        }
    }
    if matches!(
        method,
        methods::SEND_MESSAGE | methods::SEND_STREAMING_MESSAGE
    ) {
        if let Some(message) = params.get_mut("message").and_then(Value::as_object_mut) {
            let has_identity = message
                .get("metadata")
                .and_then(Value::as_object)
                .is_some_and(|metadata| {
                    metadata.contains_key("a2a-bridge.execution_id")
                        && metadata.contains_key("a2a-bridge.attempt_id")
                });
            if !has_identity {
                let correlated = message
                    .get("metadata")
                    .and_then(Value::as_object)
                    .and_then(|metadata| metadata.get("a2a-bridge.skill"))
                    .and_then(Value::as_str)
                    .is_some_and(|skill| matches!(skill, "delegate" | "fan-out"));
                let identity = if correlated {
                    bridge_core::ids::AttemptIdentity {
                        execution_id: bridge_core::ids::ExecutionId::parse(
                            CORRELATED_TEST_EXECUTION,
                        )
                        .unwrap(),
                        attempt_id: bridge_core::ids::AttemptId::mint().unwrap(),
                        ordinal: 0,
                        parent_attempt_id: None,
                    }
                } else {
                    bridge_core::ids::AttemptIdentity::initial().unwrap()
                };
                message.insert(
                    "taskId".into(),
                    Value::String(identity.execution_id.as_str().to_owned()),
                );
                let metadata = message
                    .entry("metadata")
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                if let Some(metadata) = metadata.as_object_mut() {
                    metadata.insert(
                        "a2a-bridge.execution_id".into(),
                        Value::String(identity.execution_id.as_str().to_owned()),
                    );
                    metadata.insert(
                        "a2a-bridge.attempt_id".into(),
                        Value::String(identity.attempt_id.as_str().to_owned()),
                    );
                }
            }
        }
        let requires_effective_binding = method == methods::SEND_MESSAGE
            || (method == methods::SEND_STREAMING_MESSAGE
                && params
                    .pointer("/message/metadata/a2a-bridge.skill")
                    .and_then(Value::as_str)
                    == Some("code-review"));
        if requires_effective_binding {
            if let Some(execution) = params
                .pointer("/message/metadata/a2a-bridge.execution_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                if let Some(message) = params.get_mut("message").and_then(Value::as_object_mut) {
                    message.insert("taskId".into(), execution.clone().into());
                }
                if params.get("taskId").is_some() {
                    params
                        .as_object_mut()
                        .unwrap()
                        .insert("taskId".into(), execution.into());
                }
            }
        }
    }
    axum::body::Body::from(
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .unwrap(),
    )
}

fn post_request(
    method: &str,
    params: Value,
    version: &str,
) -> axum::http::Request<axum::body::Body> {
    axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("content-type", "application/json")
        .header(SVC_PARAM_VERSION, version)
        .body(jsonrpc_body(method, params))
        .unwrap()
}

fn raw_post_request(method: &str, params: Value) -> axum::http::Request<axum::body::Body> {
    axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("content-type", "application/json")
        .header(SVC_PARAM_VERSION, "1.0")
        .body(axum::body::Body::from(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params,
            }))
            .unwrap(),
        ))
        .unwrap()
}

mod metrics_route_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn metrics_route_404_when_no_endpoint() {
        let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn metrics_route_requires_bearer_when_enabled() {
        let srv = Arc::new(
            Arc::into_inner(build(FakeBackend::new(), Arc::new(AlwaysGrant)))
                .expect("build should return unique Arc")
                .with_metrics_endpoint(Some(
                    bridge_observ::PrometheusObserver::new(
                        bridge_observ::LabelVocabulary::default(),
                    )
                    .unwrap()
                    .endpoint(),
                )),
        );
        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn metrics_route_returns_text_exposition_when_enabled_and_authorized() {
        let srv = Arc::new(
            Arc::into_inner(build(FakeBackend::new(), Arc::new(AlwaysGrant)))
                .expect("build should return unique Arc")
                .with_metrics_endpoint(Some(
                    bridge_observ::PrometheusObserver::new(
                        bridge_observ::LabelVocabulary::default(),
                    )
                    .unwrap()
                    .endpoint(),
                )),
        );
        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .header("authorization", "Bearer test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn trace_http_config_defaults_disabled() {
        let cfg = TraceHttpConfig::default();

        assert!(!cfg.enabled);
        assert_eq!(cfg.journal_max_bytes, 16_777_216);
        assert_eq!(cfg.journal_max_events, 100_000);
        assert_eq!(cfg.artifact_max_bytes, 4_194_304);
        assert_eq!(cfg.max_task_turns, 512);
    }
}

mod trace_turn_route_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use bridge_core::ids::{AgentId, ContextId, NodeId, OperationId, TaskId, WorkflowId};
    use bridge_core::orch::{TerminalUsage, UsageCost, UsageSnapshot};
    use bridge_core::ports::{TraceParent, TurnContext, TurnOutcome};
    use bridge_core::task_store::{
        MemoryTaskStore, TaskRecord, TaskRecordStatus, TaskStore, TurnLogFinalized,
        TurnLogFinished, TurnUsageFinalization,
    };
    use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};
    use std::io::Write;
    use std::time::Duration;

    fn build_with_task_store_and_trace(
        task_store: Arc<MemoryTaskStore>,
        auth: Arc<dyn AuthMiddleware>,
        trace_config: TraceHttpConfig,
    ) -> Arc<InboundServer> {
        let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
        let backend = FakeBackend::new();
        let registry: Arc<dyn AgentRegistry> = FakeRegistry::single("kiro", backend);
        let task_store_dyn: Arc<dyn TaskStore> = task_store;
        let coord = bridge_coordinator::Coordinator::new(
            Arc::new(crate::session_manager::SessionManager::new(
                registry.clone(),
                std::time::Duration::from_secs(60),
            )),
            None,
            Arc::new(std::collections::HashMap::new()),
            task_store_dyn,
            store,
            Arc::new(AutoApprove),
            registry,
            Arc::new(bridge_coordinator::clock::SystemClock),
            None,
            None,
            Arc::new(bridge_observ::NoopObserver),
            3,
        )
        .with_trace_refs_config(trace_config.enabled, trace_config.max_task_turns)
        .with_workflow_history(Ok(Arc::new(
            bridge_core::workflow_history::MemoryWorkflowHistoryStore::new(),
        )));
        Arc::new(
            InboundServer::from_coordinator(
                Arc::new(coord),
                Arc::new(AlwaysKiro),
                auth,
                "http://localhost:8080",
                Arc::new(NoDelegation),
                "kiro",
            )
            .with_trace_http_config(trace_config),
        )
    }

    fn trace_cfg(enabled: bool) -> TraceHttpConfig {
        TraceHttpConfig {
            enabled,
            journal_max_bytes: 1024,
            journal_max_events: 16,
            artifact_max_bytes: 1024,
            max_task_turns: 4,
        }
    }

    fn working_task_record(id: &str, workflow_spec_json: Option<String>) -> TaskRecord {
        TaskRecord {
            id: TaskId::parse(id).unwrap(),
            workflow: "code-review".into(),
            status: TaskRecordStatus::Working,
            result: None,
            error: None,
            created_ms: 1,
            updated_ms: 1,
            last_artifact_ms: None,
            input: "input".into(),
            workflow_spec_json,
            resume_attempts: 0,
            session_cwd: None,
            batch_id: None,
            item_id: None,
            artifacts_purged_at: None,
        }
    }

    fn completed_task_record(id: &str, workflow_spec_json: Option<String>) -> TaskRecord {
        let mut rec = working_task_record(id, workflow_spec_json);
        rec.status = TaskRecordStatus::Completed;
        rec.result = Some("done".into());
        rec.updated_ms = 2;
        rec
    }

    fn two_node_spec() -> String {
        let graph = WorkflowGraph {
            id: WorkflowId::parse("code-review").unwrap(),
            nodes: vec![
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("reviewer").unwrap(),
                    agent: AgentId::parse("codex").unwrap(),
                    prompt_template: "{{input}}".into(),
                    inputs: Vec::new(),
                    retry: None,
                    harvest_sanitization: None,
                },
                WorkflowNode {
                    model: None,
                    effort: None,
                    mode: None,
                    id: NodeId::parse("synth").unwrap(),
                    agent: AgentId::parse("codex").unwrap(),
                    prompt_template: "{{reviewer}}".into(),
                    inputs: vec![NodeId::parse("reviewer").unwrap()],
                    retry: None,
                    harvest_sanitization: None,
                },
            ],
            panel: None,
            controls: None,
        };
        bridge_coordinator::detached::encode_workflow_spec(&graph)
    }

    async fn seed_turn(
        store: &MemoryTaskStore,
        turn_id: &str,
        session_id: &str,
        task_id: Option<&str>,
    ) {
        let ctx = TurnContext {
            turn_id: bridge_core::ids::TurnId::parse(turn_id).unwrap(),
            session_id: ContextId::parse(session_id).unwrap(),
            task_id: task_id.map(|t| TaskId::parse(t).unwrap()),
            workflow: Some("code-review".into()),
            node: Some("reviewer".into()),
            attempt: 2,
            agent: "codex".into(),
            model: Some("gpt-5.5".into()),
            effort: Some("high".into()),
            mode: Some("default".into()),
            prompt_id: Some("prompt/eval".into()),
            traceparent: TraceParent::parse_header_value(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            ),
        };
        store
            .upsert_turn_finished(&TurnLogFinished {
                ctx: ctx.clone(),
                started_ms: 90,
                completed_ms: 100,
                latency: Duration::from_millis(10),
                ttft: Some(Duration::from_millis(3)),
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
                    cost: Some(UsageCost {
                        amount: 0.42,
                        currency: "USD".into(),
                    }),
                    terminal: Some(TerminalUsage {
                        total_tokens: 99,
                        input_tokens: Some(7),
                        output_tokens: Some(11),
                        thought_tokens: None,
                        cached_read_tokens: None,
                        cached_write_tokens: None,
                    }),
                    at_ms: 100,
                }),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn trace_routes_404_when_disabled_even_without_bearer() {
        let store = Arc::new(MemoryTaskStore::new());
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(false));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/turns/turn-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn trace_routes_require_bearer_when_enabled() {
        let store = Arc::new(MemoryTaskStore::new());
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/turns/turn-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::WWW_AUTHENTICATE)
                .unwrap(),
            "Bearer"
        );
        // Header invariant holds on the 401 path too.
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
    }

    #[tokio::test]
    async fn trace_routes_reject_bad_bearer() {
        let store = Arc::new(MemoryTaskStore::new());
        let srv = build_with_task_store_and_trace(store, Arc::new(RejectAuth), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/turns/turn-a")
                    .header("authorization", "Bearer bad")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn turn_route_returns_json_turn_log_row() {
        let store = Arc::new(MemoryTaskStore::new());
        seed_turn(&store, "turn-a", "ctx-a", Some("task-a")).await;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/turns/turn-a")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "application/json"
        );
        let body = body_string(resp).await;
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["turn_id"], "turn-a");
        assert_eq!(value["task_id"], "task-a");
        assert_eq!(value["input_tokens"], 7);
        assert_eq!(value["cost_currency"], "USD");
        assert_eq!(
            value["traceparent"],
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        );
    }

    #[tokio::test]
    async fn turn_route_returns_warm_turn_row() {
        let store = Arc::new(MemoryTaskStore::new());
        seed_turn(&store, "turn-warm", "ctx-warm", None).await;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/turns/turn-warm")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["turn_id"], "turn-warm");
        assert!(value["task_id"].is_null());
    }

    #[tokio::test]
    async fn journal_route_returns_ndjson_with_content_length() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-journal").unwrap();
        let op = OperationId::parse("op-journal").unwrap();
        store
            .create(&working_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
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

        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));
        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-journal/journal.jsonl")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "application/x-ndjson"
        );
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert!(resp
            .headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .is_some());
        let body = body_string(resp).await;
        assert_eq!(body.lines().count(), 1);
        assert!(body.ends_with('\n'));
    }

    #[tokio::test]
    async fn journal_route_empty_working_task_200() {
        let store = Arc::new(MemoryTaskStore::new());
        store
            .create(&working_task_record(
                "task-empty-working",
                Some(two_node_spec()),
            ))
            .await
            .unwrap();
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-empty-working/journal.jsonl")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_string(resp).await, "");
    }

    #[tokio::test]
    async fn journal_route_terminal_empty_journal_404() {
        let store = Arc::new(MemoryTaskStore::new());
        store
            .create(&completed_task_record(
                "task-empty-terminal",
                Some(two_node_spec()),
            ))
            .await
            .unwrap();
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-empty-terminal/journal.jsonl")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn journal_route_413_over_byte_limit() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-large-journal").unwrap();
        let op = OperationId::parse("op-journal").unwrap();
        store
            .create(&working_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
        store
            .record_event_sequenced(
                &task,
                &op,
                10,
                bridge_core::orch::OrchEventKind::Progress {
                    progress: bridge_core::orch::ProgressPayload::legacy("large".repeat(64)),
                },
            )
            .await
            .unwrap();

        let mut cfg = trace_cfg(true);
        cfg.journal_max_bytes = 8;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), cfg);

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-large-journal/journal.jsonl")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "application/json"
        );
    }

    #[tokio::test]
    async fn journal_route_413_over_event_limit() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-many-journal").unwrap();
        let op = OperationId::parse("op-journal").unwrap();
        store
            .create(&working_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
        for message in ["one", "two"] {
            store
                .record_event_sequenced(
                    &task,
                    &op,
                    10,
                    bridge_core::orch::OrchEventKind::Progress {
                        progress: bridge_core::orch::ProgressPayload::legacy(message),
                    },
                )
                .await
                .unwrap();
        }

        let mut cfg = trace_cfg(true);
        cfg.journal_max_events = 1;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), cfg);

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-many-journal/journal.jsonl")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn artifact_route_returns_plain_text_nosniff() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-artifact").unwrap();
        store
            .create(&completed_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
        store
            .put_node_checkpoint(
                &task,
                &NodeId::parse("reviewer").unwrap(),
                "artifact text",
                true,
                10,
            )
            .await
            .unwrap();
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-artifact/artifacts/reviewer")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(body_string(resp).await, "artifact text");
    }

    #[tokio::test]
    async fn artifact_route_validates_node_against_snapshot() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-artifact").unwrap();
        store
            .create(&completed_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
        store
            .put_node_checkpoint(
                &task,
                &NodeId::parse("reviewer").unwrap(),
                "artifact text",
                true,
                10,
            )
            .await
            .unwrap();
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-artifact/artifacts/not-in-snapshot")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn artifact_route_404_for_known_unfinished_node() {
        let store = Arc::new(MemoryTaskStore::new());
        store
            .create(&working_task_record(
                "task-unfinished",
                Some(two_node_spec()),
            ))
            .await
            .unwrap();
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-unfinished/artifacts/reviewer")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn artifact_route_413_when_output_too_large() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-large-artifact").unwrap();
        store
            .create(&completed_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
        store
            .put_node_checkpoint(
                &task,
                &NodeId::parse("reviewer").unwrap(),
                "abcdef",
                true,
                10,
            )
            .await
            .unwrap();

        let mut cfg = trace_cfg(true);
        cfg.artifact_max_bytes = 5;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), cfg);

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-large-artifact/artifacts/reviewer")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn node_id_invalid_maps_to_404() {
        let store = Arc::new(MemoryTaskStore::new());
        store
            .create(&working_task_record(
                "task-invalid-node",
                Some(two_node_spec()),
            ))
            .await
            .unwrap();
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        // Single-segment invalid node id ("BAD" — uppercase fails the [a-z0-9_-]+
        // grammar): this reaches the handler and exercises the NodeId::parse rejection
        // branch, unlike a `../secret` segment which would fail route matching instead.
        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/task-invalid-node/artifacts/BAD")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn task_status_includes_usage_and_trace_refs() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-status").unwrap();
        store
            .create(&working_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
        seed_turn(&store, "turn-status", "ctx-status", Some(task.as_str())).await;
        store
            .put_node_checkpoint(
                &task,
                &NodeId::parse("reviewer").unwrap(),
                "artifact",
                true,
                10,
            )
            .await
            .unwrap();

        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));
        let status = srv.coordinator().status(None, Some(task)).await.unwrap();

        match status {
            StatusDto::Task(dto) => {
                assert!(dto.usage.is_some());
                let trace = dto.trace.unwrap();
                assert_eq!(trace.journal.unwrap(), "/tasks/task-status/journal.jsonl");
                assert_eq!(trace.turns.unwrap(), vec!["/turns/turn-status"]);
                assert_eq!(
                    trace.artifacts.unwrap().get("reviewer").unwrap(),
                    "/tasks/task-status/artifacts/reviewer"
                );
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }
    }

    #[tokio::test]
    async fn task_status_usage_present_when_traces_disabled() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-status-no-trace").unwrap();
        store
            .create(&working_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
        seed_turn(
            &store,
            "turn-status-no-trace",
            "ctx-status",
            Some(task.as_str()),
        )
        .await;

        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(false));
        let status = srv.coordinator().status(None, Some(task)).await.unwrap();

        match status {
            StatusDto::Task(dto) => {
                assert!(dto.usage.is_some());
                assert!(dto.trace.is_none());
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }
    }

    #[tokio::test]
    async fn usage_uncapped_beyond_max_task_turns() {
        let store = Arc::new(MemoryTaskStore::new());
        let task = TaskId::parse("task-uncapped").unwrap();
        store
            .create(&working_task_record(task.as_str(), Some(two_node_spec())))
            .await
            .unwrap();
        for i in 0..5 {
            seed_turn(
                &store,
                &format!("turn-uncapped-{i}"),
                "ctx-uncapped",
                Some(task.as_str()),
            )
            .await;
        }

        let mut cfg = trace_cfg(true);
        cfg.max_task_turns = 2;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), cfg);
        let status = srv.coordinator().status(None, Some(task)).await.unwrap();

        match status {
            StatusDto::Task(dto) => {
                assert_eq!(dto.trace.unwrap().turns.unwrap().len(), 2);
                assert_eq!(dto.usage.unwrap().terminal.unwrap().input_tokens, Some(35));
            }
            StatusDto::Session(_) => panic!("expected task status"),
        }
    }

    async fn ensure_idle_session(srv: &Arc<InboundServer>, ctx: &ContextId) {
        for _ in 0..50 {
            if matches!(
                srv.coordinator()
                    .session_manager
                    .status(ctx)
                    .await
                    .as_ref()
                    .map(|s| s.state),
                Some("idle")
            ) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    async fn warm_session_for_trace(srv: &Arc<InboundServer>, ctx: &ContextId) {
        let _ = router(srv.clone())
            .oneshot(post_request(
                methods::SEND_MESSAGE,
                json!({
                    "message": {
                        "contextId": ctx.as_str(),
                        "text": "warm turn",
                        "metadata": { "a2a-bridge.agent": "kiro" }
                    }
                }),
                "1.0",
            ))
            .await
            .unwrap();
        ensure_idle_session(srv, ctx).await;
    }

    #[tokio::test]
    async fn session_status_includes_latest_warm_turn_trace_ref() {
        let store = Arc::new(MemoryTaskStore::new());
        seed_turn(&store, "turn-warm-latest", "ctx-warm-status", None).await;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));
        let ctx = ContextId::parse("ctx-warm-status").unwrap();

        warm_session_for_trace(&srv, &ctx).await;

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("content-type", "application/json")
                    .header(SVC_PARAM_VERSION, A2A_PINNED_VERSION)
                    .header("authorization", "Bearer ok")
                    .body(jsonrpc_body(
                        "SessionStatus",
                        json!({ "contextId": "ctx-warm-status" }),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["result"]["trace"]["turn"], "/turns/turn-warm-latest");
        // Warm session without terminal usage omits `usage.terminal`.
        assert!(value["result"]["usage"].get("terminal").is_none());
    }

    #[tokio::test]
    async fn session_status_projects_partial_terminal_usage() {
        let store = Arc::new(MemoryTaskStore::new());
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(false));
        let ctx = ContextId::parse("ctx-warm-partial-usage").unwrap();

        warm_session_for_trace(&srv, &ctx).await;
        let turn = srv
            .coordinator()
            .session_manager
            .checkout_existing_turn(&ctx)
            .await
            .unwrap();
        srv.coordinator()
            .session_manager
            .record_usage(
                &ctx,
                turn.generation,
                &turn.op,
                UsageSnapshot {
                    terminal: Some(TerminalUsage {
                        total_tokens: 321,
                        input_tokens: None,
                        output_tokens: Some(21),
                        thought_tokens: None,
                        cached_read_tokens: None,
                        cached_write_tokens: None,
                    }),
                    at_ms: 42,
                    ..Default::default()
                },
            )
            .await;
        srv.coordinator()
            .session_manager
            .finish_turn(&ctx, turn.generation, &turn.op)
            .await;

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("content-type", "application/json")
                    .header(SVC_PARAM_VERSION, A2A_PINNED_VERSION)
                    .header("authorization", "Bearer ok")
                    .body(jsonrpc_body(
                        "SessionStatus",
                        json!({ "contextId": "ctx-warm-partial-usage" }),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["result"]["usage"]["terminal"]["totalTokens"], 321);
        assert_eq!(value["result"]["usage"]["terminal"]["outputTokens"], 21);
        assert!(value["result"]["usage"]["terminal"]
            .get("inputTokens")
            .is_none());
        assert!(value["result"]["usage"].get("terminal_partial").is_none());
    }

    #[tokio::test]
    async fn session_status_omits_trace_when_traces_disabled() {
        let store = Arc::new(MemoryTaskStore::new());
        seed_turn(&store, "turn-warm-disabled", "ctx-warm-disabled", None).await;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(false));
        let ctx = ContextId::parse("ctx-warm-disabled").unwrap();

        warm_session_for_trace(&srv, &ctx).await;

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("content-type", "application/json")
                    .header(SVC_PARAM_VERSION, A2A_PINNED_VERSION)
                    .header("authorization", "Bearer ok")
                    .body(jsonrpc_body(
                        "SessionStatus",
                        json!({ "contextId": "ctx-warm-disabled" }),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_string(resp).await;
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(value["result"].get("trace").is_none());
    }

    #[tokio::test]
    async fn metrics_and_traces_independent() {
        let store = Arc::new(MemoryTaskStore::new());

        let metrics_only = Arc::new(
            Arc::into_inner(build_with_task_store_and_trace(
                store.clone(),
                Arc::new(AlwaysGrant),
                trace_cfg(false),
            ))
            .expect("unique server arc")
            .with_metrics_endpoint(Some(
                bridge_observ::PrometheusObserver::new(bridge_observ::LabelVocabulary::default())
                    .unwrap()
                    .endpoint(),
            )),
        );

        let metrics_resp = router(metrics_only.clone())
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(metrics_resp.status(), StatusCode::UNAUTHORIZED);

        let trace_resp = router(metrics_only)
            .oneshot(
                Request::builder()
                    .uri("/turns/turn-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(trace_resp.status(), StatusCode::NOT_FOUND);

        let traces_only =
            build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));
        let trace_resp = router(traces_only.clone())
            .oneshot(
                Request::builder()
                    .uri("/turns/turn-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(trace_resp.status(), StatusCode::UNAUTHORIZED);

        let metrics_resp = router(traces_only)
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(metrics_resp.status(), StatusCode::NOT_FOUND);
    }

    #[derive(Clone)]
    struct SharedLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for SharedLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn trace_routes_audit_success_and_failure() {
        let store = Arc::new(MemoryTaskStore::new());
        seed_turn(&store, "turn-audit", "ctx-audit", Some("task-audit")).await;
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer_logs = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::level_filters::LevelFilter::TRACE)
            .json()
            .with_writer(move || SharedLogWriter(writer_logs.clone()))
            .finish();
        // MUST be set_global_default, not the thread-local set_default: the many other
        // trace-route tests call `audit_trace_fetch` with no subscriber, which caches the
        // `trace_fetch` callsite's interest as disabled process-wide. Only setting a GLOBAL
        // default rebuilds that interest cache; a thread-local set_default leaves the callsite
        // cached-off and the event is never captured under parallel test execution.
        // This test is the sole global-subscriber setter in the crate, so first-call-wins holds.
        let _global_default = tracing::subscriber::set_global_default(subscriber);

        let ok = router(srv.clone())
            .oneshot(
                Request::builder()
                    .uri("/turns/turn-audit")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        let missing = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/turns/missing-audit")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let log_text = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
        assert!(log_text.contains("\"message\":\"trace_fetch\""));
        assert!(log_text.contains("\"route\":\"turn_row\""));
        assert!(log_text.contains("\"turn_id\":\"turn-audit\""));
        assert!(log_text.contains("\"status\":200"));
        assert!(log_text.contains("\"status\":404"));
        assert!(!log_text.contains("Bearer ok"));
    }

    #[tokio::test]
    async fn trace_ref_after_purge_returns_404() {
        let store = Arc::new(MemoryTaskStore::new());
        let srv = build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

        let resp = router(srv)
            .oneshot(
                Request::builder()
                    .uri("/tasks/purged-task/journal.jsonl")
                    .header("authorization", "Bearer ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}

async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Extract all `data:` payloads from an SSE body (one per line starting with "data: ").
fn sse_data_payloads(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|s| s.trim_end_matches('\r').to_owned())
        .collect()
}

fn artifact_text_from_stream_response(sr: &a2a::StreamResponse) -> Option<String> {
    match sr {
        a2a::StreamResponse::ArtifactUpdate(e) => {
            let data = serde_json::to_value(&e.artifact).unwrap();
            data["parts"][0]["text"].as_str().map(str::to_owned)
        }
        _ => None,
    }
}

#[tokio::test]
async fn streaming_message_yields_artifact_event() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    // The SSE event: field names are still present.
    assert!(
        body.contains("artifact-update"),
        "SSE body should contain an artifact frame: {body}"
    );
    assert!(
        body.contains("PONG"),
        "artifact should carry the text: {body}"
    );
    // The data: payloads must parse as real a2a::StreamResponse — conformance check.
    let payloads = sse_data_payloads(&body);
    assert!(!payloads.is_empty(), "no data payloads in SSE body: {body}");
    // Final frame is now the terminal statusUpdate(Completed); artifact is penultimate.
    let last = payloads.last().unwrap();
    let sr: a2a::StreamResponse = serde_json::from_str(last)
        .unwrap_or_else(|e| panic!("last data payload must parse as StreamResponse: {e}: {last}"));
    assert!(
        matches!(
            &sr,
            a2a::StreamResponse::StatusUpdate(e)
                if e.status.state == a2a::TaskState::Completed
        ),
        "final frame must be terminal statusUpdate(Completed): {last}"
    );
    // The penultimate frame must be the artifact.
    let penultimate = &payloads[payloads.len() - 2];
    let sr2: a2a::StreamResponse = serde_json::from_str(penultimate).unwrap_or_else(|e| {
        panic!("penultimate data payload must parse as StreamResponse: {e}: {penultimate}")
    });
    assert!(
        matches!(sr2, a2a::StreamResponse::ArtifactUpdate(_)),
        "penultimate frame must be ArtifactUpdate: {penultimate}"
    );
}

#[tokio::test]
async fn streaming_message_yields_full_multichunk_artifact() {
    let srv = build(
        MultiChunkBackend::new(vec!["FOO", "BAR"], "end_turn"),
        Arc::new(AlwaysGrant),
    );
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let payloads = sse_data_payloads(&body);
    assert!(!payloads.is_empty(), "no data payloads in SSE body: {body}");
    let artifact_texts: Vec<String> = payloads
        .iter()
        .filter_map(|p| serde_json::from_str::<a2a::StreamResponse>(p).ok())
        .filter_map(|sr| artifact_text_from_stream_response(&sr))
        .collect();
    assert_eq!(artifact_texts, vec!["FOOBAR"], "SSE body: {body}");
}

#[tokio::test]
async fn streaming_preserves_order_artifact_before_terminal_status() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    let body = body_string(resp).await;
    let last_artifact = body.rfind("artifact-update");
    assert!(last_artifact.is_some(), "no artifact frame: {body}");
    // All data: payloads must parse as a2a::StreamResponse (wire-conformance).
    let payloads = sse_data_payloads(&body);
    for payload in &payloads {
        let _: a2a::StreamResponse = serde_json::from_str(payload).unwrap_or_else(|e| {
            panic!("data payload must parse as StreamResponse: {e}: {payload}")
        });
    }
    // The last parsed payload must be the terminal statusUpdate(Completed).
    let last_sr: a2a::StreamResponse = serde_json::from_str(payloads.last().unwrap()).unwrap();
    assert!(
        matches!(
            &last_sr,
            a2a::StreamResponse::StatusUpdate(e)
                if e.status.state == a2a::TaskState::Completed
        ),
        "final frame must be terminal statusUpdate(Completed)"
    );
    // The penultimate must be the ArtifactUpdate.
    let penultimate: a2a::StreamResponse =
        serde_json::from_str(&payloads[payloads.len() - 2]).unwrap();
    assert!(
        matches!(penultimate, a2a::StreamResponse::ArtifactUpdate(_)),
        "penultimate frame must be ArtifactUpdate"
    );
}

#[tokio::test]
async fn streaming_cancelled_done_yields_terminal_canceled() {
    // A local turn ending with Done{stop_reason:"cancelled"} must produce a
    // terminal statusUpdate(Canceled) — NOT Completed.
    let srv = build(Arc::new(CancelledBackend), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let payloads = sse_data_payloads(&body);
    assert!(!payloads.is_empty(), "no data payloads in SSE body: {body}");
    // Exactly one terminal frame, and it is Canceled.
    let last_sr: a2a::StreamResponse = serde_json::from_str(payloads.last().unwrap()).unwrap();
    assert!(
        matches!(
            &last_sr,
            a2a::StreamResponse::StatusUpdate(e)
                if e.status.state == a2a::TaskState::Canceled
        ),
        "final frame must be terminal statusUpdate(Canceled): {}",
        payloads.last().unwrap()
    );
    // No Completed terminal should appear (the producer must not append one).
    let completed_terminals = payloads
        .iter()
        .filter_map(|p| serde_json::from_str::<a2a::StreamResponse>(p).ok())
        .filter(|sr| {
            matches!(sr, a2a::StreamResponse::StatusUpdate(e)
                    if e.status.state == a2a::TaskState::Completed)
        })
        .count();
    assert_eq!(
        completed_terminals, 0,
        "a cancelled turn must not emit a Completed terminal: {body}"
    );
    // Ordering guard: an ArtifactUpdate must appear before the Canceled terminal.
    // The translator emits Artifact then Terminal(Canceled); the SSE layer must
    // preserve that order. Mirror the pattern in streaming_message_yields_artifact_event:
    // assert the penultimate payload is an ArtifactUpdate.
    assert!(
        payloads.len() >= 2,
        "must have at least artifact + terminal frames: {body}"
    );
    let penultimate: a2a::StreamResponse = serde_json::from_str(&payloads[payloads.len() - 2])
        .unwrap_or_else(|e| {
            panic!(
                "penultimate payload must parse as StreamResponse: {e}: {}",
                &payloads[payloads.len() - 2]
            )
        });
    assert!(
        matches!(penultimate, a2a::StreamResponse::ArtifactUpdate(_)),
        "penultimate frame must be ArtifactUpdate before the Canceled terminal: {}",
        &payloads[payloads.len() - 2]
    );
}

#[tokio::test]
async fn unary_cancelled_done_returns_canceled_state() {
    // The unary local path must report TASK_STATE_CANCELED for a cancelled turn.
    let srv = build(Arc::new(CancelledBackend), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["task"]["state"], "TASK_STATE_CANCELED");
    assert_eq!(v["result"]["artifact"]["text"], "PARTIAL");
}

#[tokio::test]
async fn unary_cancelled_done_returns_full_partial_artifact() {
    let srv = build(
        MultiChunkBackend::new(vec!["PAR", "TIAL"], STOP_REASON_CANCELLED),
        Arc::new(AlwaysGrant),
    );
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["task"]["state"], "TASK_STATE_CANCELED");
    assert_eq!(v["result"]["artifact"]["text"], "PARTIAL");
}

#[tokio::test]
async fn cancel_task_propagates_to_backend() {
    let backend = FakeBackend::new();
    let srv = build(backend.clone(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "task-7" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        backend.cancelled.load(Ordering::SeqCst),
        "cancel must reach the backend"
    );
}

/// #10 slice 7: the adapter reads ALL turn-lifecycle state through the Coordinator
/// it was built `from_coordinator` over — Arc identity, not merely equal contents.
/// This is the anti-split-brain guarantee: a mutation on any surface is visible to
/// all. Guards a future edit that points a forwarder at a fresh Arc.
#[tokio::test]
async fn from_coordinator_shares_state_identity() {
    let registry: Arc<dyn AgentRegistry> = FakeRegistry::single("kiro", FakeBackend::new());
    let session_store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let policy: Arc<dyn PolicyEngine> = Arc::new(AutoApprove);
    let task_store: Arc<dyn bridge_core::task_store::TaskStore> =
        Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let perm = PermissionRegistry::new();
    // Build a real executor so the `executor()` forwarder identity is asserted
    // (workflow dispatch reads it; a fresh-Arc repoint would silently diverge).
    let executor = Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
        registry.clone(),
    ));
    let coord = coordinator_over(
        registry,
        session_store,
        policy,
        Some(Arc::clone(&executor)),
        std::collections::HashMap::new(),
        task_store,
        Some(perm),
        None,
        None,
    );
    assert!(matches!(
        coord.workflow_history(),
        Some(Err(
            bridge_core::workflow_history::LedgerUnavailableReason::Open
        ))
    ));

    let srv = InboundServer::from_coordinator(
        Arc::clone(&coord),
        Arc::new(AlwaysKiro),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    );

    // The held handle is the same Arc<Coordinator>.
    assert!(Arc::ptr_eq(srv.coordinator(), &coord));

    // The four maps (split-brain critical).
    assert!(Arc::ptr_eq(srv.bindings(), &coord.bindings()), "bindings");
    assert!(
        Arc::ptr_eq(srv.workflow_cancels(), &coord.workflow_cancels()),
        "workflow_cancels"
    );
    assert!(
        Arc::ptr_eq(srv.workflow_runs(), &coord.workflow_runs()),
        "workflow_runs"
    );
    assert!(
        Arc::ptr_eq(srv.progress_hubs(), &coord.progress_hubs()),
        "progress_hubs"
    );

    // Stores + ports.
    assert!(
        Arc::ptr_eq(&srv.store, &coord.session_store()),
        "session_store"
    );
    assert!(
        Arc::ptr_eq(srv.task_store(), &coord.task_store()),
        "task_store"
    );
    assert!(Arc::ptr_eq(srv.registry(), &coord.registry()), "registry");
    assert!(Arc::ptr_eq(srv.policy(), &coord.policy()), "policy");

    // Session manager + Option-wrapped shared state.
    assert!(
        Arc::ptr_eq(srv.session_manager(), &coord.session_manager),
        "session_manager"
    );
    assert!(
        Arc::ptr_eq(srv.workflows(), &coord.workflows()),
        "workflows"
    );
    assert!(
        Arc::ptr_eq(
            srv.executor().as_ref().unwrap(),
            coord.executor().as_ref().unwrap()
        ),
        "executor"
    );
    assert!(
        Arc::ptr_eq(
            srv.permission_registry().as_ref().unwrap(),
            coord.permission_registry().as_ref().unwrap()
        ),
        "permission_registry"
    );
}

/// Warm, coordinator-backed server (same shape as
/// `warm_server_with_permission_registry`, but the sm + permission registry are
/// owned by a Coordinator the adapter adopts). Returns the SHARED sm + registry
/// so a test can observe the effects of coordinator-routed inject/permit.
fn warm_coordinator_server_with_permission_registry() -> (
    Arc<InboundServer>,
    Arc<crate::session_manager::SessionManager>,
    Arc<bridge_core::permission::PermissionRegistry>,
) {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend as Arc<dyn AgentBackend>)],
    );
    let registry_dyn: Arc<dyn AgentRegistry> = registry;
    let session_store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let perm_registry = bridge_core::permission::PermissionRegistry::new();
    let executor = Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
        registry_dyn.clone(),
    ));
    let session_manager = Arc::new(
        crate::session_manager::SessionManager::new(
            registry_dyn.clone(),
            std::time::Duration::from_secs(60),
        )
        .with_permission_registry(Arc::clone(&perm_registry)),
    );
    let coord = bridge_coordinator::Coordinator::new(
        Arc::clone(&session_manager),
        Some(executor),
        Arc::new(std::collections::HashMap::new()),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        session_store,
        Arc::new(AutoApprove),
        registry_dyn,
        Arc::new(bridge_coordinator::clock::SystemClock),
        None,
        None,
        Arc::new(bridge_observ::NoopObserver),
        3,
    )
    .with_workflow_history(Ok(Arc::new(
        bridge_core::workflow_history::MemoryWorkflowHistoryStore::new(),
    )))
    .with_permission_registry(Arc::clone(&perm_registry));
    let coord = Arc::new(coord);
    let sm = session_manager;
    let srv = Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    (srv, sm, perm_registry)
}

/// #10 slice 3: SessionInject + SessionPermit route through the Coordinator and
/// land on the SAME shared session_manager / permission_registry (proven by
/// observing the shared handles after the coordinator-routed RPCs).
#[tokio::test]
async fn inject_and_permit_delegate_through_coordinator() {
    let (srv, sm, perm_registry) = warm_coordinator_server_with_permission_registry();

    // Warm the context (adapter path, unchanged) so inject has a live handle.
    let ctx = ContextId::parse("c-coord-inject").unwrap();
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": {
                "contextId": "c-coord-inject",
                "text": "go",
                "metadata": { "a2a-bridge.agent": "a" }
            }}),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;

    // SessionInject through the coordinator queues onto the shared sm.
    let resp = router(srv.clone())
        .oneshot(post_request(
            "SessionInject",
            json!({ "contextId": "c-coord-inject", "text": "queued" }),
            "1.0",
        ))
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["result"]["queued"], 1, "{v}");
    assert_eq!(
        sm.pending_inject_count(&ctx).await,
        1,
        "coordinator-routed inject must queue onto the shared session_manager"
    );

    // SessionPermit through the coordinator resolves on the shared registry.
    let (rx, _guard) = register_pending_permission(&perm_registry, "c-coord-permit", "req-c");
    let resp = router(srv)
        .oneshot(post_request(
            "SessionPermit",
            json!({
                "contextId": "c-coord-permit",
                "generation": 1,
                "op": "turn-1",
                "requestId": "req-c",
                "decision": { "decision": "approve", "optionId": "ok" }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["result"]["resolved"], true, "{v}");
    assert!(matches!(
        rx.await.unwrap(),
        bridge_core::permission::PermissionResolution::Decided(_)
    ));
}

/// #10 slice 5: SessionClear (incl. `force = true`) routes through
/// `coordinator.clear(force)` and clears the SHARED session — cleared + a new
/// generation on the shared session_manager.
#[tokio::test]
async fn session_clear_delegates_through_coordinator() {
    let (srv, _sm, _perm) = warm_coordinator_server_with_permission_registry();

    // Warm a context (adapter path, unchanged).
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": {
                "contextId": "c-coord-clear",
                "text": "go",
                "metadata": { "a2a-bridge.agent": "a" }
            }}),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;

    // SessionClear force=true through the coordinator → cleared + bumped generation.
    let resp = router(srv)
        .oneshot(post_request(
            "SessionClear",
            json!({ "contextId": "c-coord-clear", "force": true }),
            "1.0",
        ))
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["result"]["cleared"], true, "{v}");
    assert!(
        v["result"]["generation"].as_u64().is_some(),
        "clear must report the new generation: {v}"
    );
}

#[tokio::test]
async fn unknown_version_header_rejected() {
    // A panicking backend proves the pipeline (prompt) is never reached.
    let srv = build(Arc::new(PanicBackend), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "9.9",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    assert!(body.contains("error"), "expected JSON-RPC error: {body}");
    assert!(
        body.contains("version mismatch"),
        "expected version mismatch message: {body}"
    );
}

#[tokio::test]
async fn rejecting_auth_blocks_before_routing() {
    // RejectAuth + PanicBackend: if auth didn't short-circuit, prompt would panic.
    let srv = build(Arc::new(PanicBackend), Arc::new(RejectAuth));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    let body = body_string(resp).await;
    assert!(
        body.contains("error"),
        "auth rejection should error: {body}"
    );
    assert!(
        body.contains("auth required"),
        "expected auth-required message: {body}"
    );
}

#[tokio::test]
async fn unauthenticated_unary_with_malformed_identity_gets_auth_refusal_without_echo() {
    let backend = FakeBackend::new();
    let srv = build(backend.clone(), Arc::new(RejectAuth));
    let task_store = srv.coordinator().task_store();
    let response = router(srv)
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": "malformed-request-task",
                "message": {
                    "taskId": "malformed-message-task",
                    "text": "ping",
                    "metadata": {
                        "a2a-bridge.execution_id": "not-an-execution-id",
                        "a2a-bridge.attempt_id": "not-an-attempt-id"
                    }
                }
            }),
        ))
        .await
        .unwrap();

    let body = body_string(response).await;
    assert!(body.contains("auth required"), "unexpected refusal: {body}");
    for secret in [
        "malformed-request-task",
        "malformed-message-task",
        "not-an-execution-id",
        "not-an-attempt-id",
    ] {
        assert!(
            !body.contains(secret),
            "auth-first refusal must not echo untrusted identity {secret:?}: {body}"
        );
    }
    assert!(task_store.list(10).await.unwrap().is_empty());
    assert!(!backend.prompted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn run_batch_rpc_requires_auth() {
    // Whole-branch review: batch RPCs must authorize like the Session* RPCs. RejectAuth
    // must short-circuit RunBatch before it touches batch state (or the "batch not
    // configured" path).
    let srv = build(Arc::new(PanicBackend), Arc::new(RejectAuth));
    let resp = router(srv)
        .oneshot(post_request(
            "RunBatch",
            json!({ "workflow": "code", "items": [{ "input": "x" }] }),
            "1.0",
        ))
        .await
        .unwrap();
    let body = body_string(resp).await;
    assert!(
        body.contains("auth required"),
        "RunBatch must reject unauthenticated callers: {body}"
    );
}

#[tokio::test]
async fn serves_agent_card() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(
            axum::http::Request::builder()
                .method("GET")
                .uri("/.well-known/agent-card.json")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let card: Value = serde_json::from_str(&body).unwrap();
    let skills = card["skills"].as_array().unwrap();
    // Updated for Task 5a: three skills (code, delegate, fan-out).
    assert_eq!(skills.len(), 3);
    assert!(skills.iter().any(|s| s["id"] == "code"));
    assert!(skills.iter().any(|s| s["id"] == "delegate"));
    assert!(skills.iter().any(|s| s["id"] == "fan-out"));
}

#[tokio::test]
async fn unary_missing_identity_refuses_before_provider_effects() {
    let backend = FakeBackend::new();
    let srv = build(backend.clone(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(body["error"]["data"]["pre_effect"], true);
    assert_eq!(body["error"]["data"]["execution_id"], Value::Null);
    assert_eq!(body["error"]["data"]["attempt_id"], Value::Null);
    assert!(!backend.prompted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn unary_routed_task_mismatch_refuses_and_echoes_supplied_locators() {
    let backend = FakeBackend::new();
    let srv = build(backend.clone(), Arc::new(AlwaysGrant));
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let resp = router(srv)
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": "legacy-route-task",
                "message": {
                    "taskId": identity.execution_id.as_str(),
                    "text": "ping",
                    "metadata": {
                        "a2a-bridge.execution_id": identity.execution_id.as_str(),
                        "a2a-bridge.attempt_id": identity.attempt_id.as_str()
                    }
                }
            }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(body["error"]["data"]["pre_effect"], true);
    assert_eq!(
        body["error"]["data"]["execution_id"],
        identity.execution_id.as_str()
    );
    assert_eq!(
        body["error"]["data"]["attempt_id"],
        identity.attempt_id.as_str()
    );
    assert_eq!(
        body["error"]["data"]["task_id"],
        identity.execution_id.as_str()
    );
    assert_eq!(
        body["error"]["data"]["request_task_id"],
        "legacy-route-task"
    );
    assert!(!backend.prompted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn released_route_runs_once_only_after_direct_admission() {
    let backend = FakeBackend::new();
    let registry = FakeRegistry::single("kiro", backend.clone());
    let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let route_calls = Arc::new(AtomicUsize::new(0));
    let route = Arc::new(CountingReleasedRoute {
        calls: route_calls.clone(),
    });
    let sessions = Arc::new(FakeStore::default());
    let coordinator = coordinator_over_with_workflow_history(
        registry.clone(),
        sessions.clone(),
        Arc::new(AutoApprove),
        None,
        std::collections::HashMap::new(),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        None,
        None,
        None,
        Ok(history.clone()),
    );
    let server = Arc::new(InboundServer::from_coordinator(
        coordinator,
        route,
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ));

    let collision = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let collision_task = TaskId::parse(collision.execution_id.as_str()).unwrap();
    history
        .reserve(&bridge_core::workflow_history::AttemptReservation {
            identity: collision.clone(),
            task_id: Some(collision_task.clone()),
            workflow: "direct".into(),
            task_class: "direct".into(),
            surface: bridge_core::workflow_history::ExecutionSurface::Mcp,
            policy: "r2f0a".into(),
            workload_fingerprint: "cross-surface-existing".into(),
            started_ms: 1,
            workload_fingerprint_complete: false,
            prompt_acceptance: "not_dispatched".into(),
            pinned: false,
        })
        .await
        .unwrap();

    let refusal = router(server.clone())
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": collision.execution_id.as_str(),
                "message": {
                    "taskId": collision.execution_id.as_str(),
                    "text": "must not route",
                    "metadata": {
                        "a2a-bridge.execution_id": collision.execution_id.as_str(),
                        "a2a-bridge.attempt_id": collision.attempt_id.as_str()
                    }
                }
            }),
        ))
        .await
        .unwrap();
    let refusal: Value = serde_json::from_str(&body_string(refusal).await).unwrap();
    assert!(refusal.get("error").is_some(), "{refusal}");
    assert_eq!(route_calls.load(Ordering::SeqCst), 0);
    assert!(
        registry.observed().is_empty(),
        "collision reached registry resolution"
    );
    assert!(!backend.prompted.load(Ordering::SeqCst));
    assert_eq!(sessions.session_for(&collision_task).await.unwrap(), None);

    let omitted = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let omitted_response = router(server.clone())
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": omitted.execution_id.as_str(),
                "message": {
                    "taskId": omitted.execution_id.as_str(),
                    "text": "use default",
                    "metadata": {
                        "a2a-bridge.execution_id": omitted.execution_id.as_str(),
                        "a2a-bridge.attempt_id": omitted.attempt_id.as_str()
                    }
                }
            }),
        ))
        .await
        .unwrap();
    let omitted_body: Value = serde_json::from_str(&body_string(omitted_response).await).unwrap();
    assert!(omitted_body.get("error").is_none(), "{omitted_body}");
    assert_eq!(route_calls.load(Ordering::SeqCst), 1);
    let omitted_row = history
        .attempt(&omitted.attempt_id)
        .await
        .unwrap()
        .expect("real unary attempt row exists");
    let omitted_terminal = omitted_row.terminal.expect("real unary row terminalized");
    assert_eq!(omitted_terminal.work_ms, 0);
    assert!(omitted_terminal.phase_durations.is_empty());
    assert!(!omitted_terminal.telemetry_complete);
    let unary_report = bridge_core::workflow_history::report(
        0,
        i64::MAX,
        &history.completed_between(0, i64::MAX).await.unwrap(),
    );
    assert_eq!(unary_report.calibration_sample_count, 0);
    assert!(
        unary_report.excluded.contains_key("telemetry_incomplete"),
        "real direct-unary rows must be excluded from healthy calibration"
    );

    backend.prompted.store(false, Ordering::SeqCst);
    let explicit = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let explicit_response = router(server.clone())
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": explicit.execution_id.as_str(),
                "message": {
                    "taskId": explicit.execution_id.as_str(),
                    "text": "use explicit",
                    "metadata": {
                        "a2a-bridge.agent": "kiro",
                        "a2a-bridge.execution_id": explicit.execution_id.as_str(),
                        "a2a-bridge.attempt_id": explicit.attempt_id.as_str()
                    }
                }
            }),
        ))
        .await
        .unwrap();
    let explicit_body: Value = serde_json::from_str(&body_string(explicit_response).await).unwrap();
    assert!(explicit_body.get("error").is_none(), "{explicit_body}");
    assert_eq!(route_calls.load(Ordering::SeqCst), 2);
    assert!(backend.prompted.load(Ordering::SeqCst));

    for skill in ["delegate", "route-error"] {
        backend.prompted.store(false, Ordering::SeqCst);
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = TaskId::parse(identity.execution_id.as_str()).unwrap();
        let calls_before = route_calls.load(Ordering::SeqCst);
        let resolutions_before = registry.observed().len();
        let response = router(server.clone())
            .oneshot(raw_post_request(
                methods::SEND_MESSAGE,
                json!({
                    "taskId": identity.execution_id.as_str(),
                    "message": {
                        "taskId": identity.execution_id.as_str(),
                        "text": "must stop after compatibility routing",
                        "metadata": {
                            "a2a-bridge.skill": skill,
                            "a2a-bridge.execution_id": identity.execution_id.as_str(),
                            "a2a-bridge.attempt_id": identity.attempt_id.as_str()
                        }
                    }
                }),
            ))
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert!(body.get("error").is_some(), "{body}");
        assert_eq!(route_calls.load(Ordering::SeqCst), calls_before + 1);
        assert_eq!(registry.observed().len(), resolutions_before);
        assert!(!backend.prompted.load(Ordering::SeqCst));
        assert_eq!(sessions.session_for(&task).await.unwrap(), None);

        let row = history
            .attempt(&identity.attempt_id)
            .await
            .unwrap()
            .expect("admitted compatibility-route attempt exists");
        assert_eq!(row.reservation.prompt_acceptance, "not_dispatched");
        let terminal = row.terminal.expect("route failure terminalized");
        assert_eq!(terminal.outcome, "failed");
        assert_eq!(terminal.terminal_reason, "route_failed");
        assert_eq!(terminal.prompt_acceptance, "not_dispatched");
        assert_eq!(terminal.cleanup_disposition, "not_needed");
    }
}
#[tokio::test]
async fn released_route_terminal_failure_takes_precedence() {
    let backend = FakeBackend::new();
    let registry = FakeRegistry::single("kiro", backend.clone());
    let history = Arc::new(FanoutPromptBarrierHistory::default());
    history.fail_terminal.store(true, Ordering::SeqCst);
    let route_calls = Arc::new(AtomicUsize::new(0));
    let sessions = Arc::new(FakeStore::default());
    let coordinator = coordinator_over_with_workflow_history(
        registry.clone(),
        sessions.clone(),
        Arc::new(AutoApprove),
        None,
        std::collections::HashMap::new(),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        None,
        None,
        None,
        Ok(history.clone()),
    );
    let server = Arc::new(InboundServer::from_coordinator(
        coordinator,
        Arc::new(CountingReleasedRoute {
            calls: route_calls.clone(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ));
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = TaskId::parse(identity.execution_id.as_str()).unwrap();

    let response = router(server)
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": identity.execution_id.as_str(),
                "message": {
                    "taskId": identity.execution_id.as_str(),
                    "text": "terminal settlement must win",
                    "metadata": {
                        "a2a-bridge.skill": "route-error",
                        "a2a-bridge.execution_id": identity.execution_id.as_str(),
                        "a2a-bridge.attempt_id": identity.attempt_id.as_str()
                    }
                }
            }),
        ))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("durable evidence unavailable: io"));
    assert_eq!(route_calls.load(Ordering::SeqCst), 1);
    assert!(registry.observed().is_empty());
    assert!(!backend.prompted.load(Ordering::SeqCst));
    assert_eq!(sessions.session_for(&task).await.unwrap(), None);
    assert!(history
        .inner
        .attempt(&identity.attempt_id)
        .await
        .unwrap()
        .expect("admitted row remains inspectable")
        .terminal
        .is_none());
}

#[tokio::test]
async fn unary_send_message_returns_artifact() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["artifact"]["text"], "PONG");
}
#[tokio::test]
async fn r2f0b_real_unary_router_persists_v1_evidence_and_activity() {
    let backend = UnaryEvidenceBackend::new();
    let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let coordinator = coordinator_over_with_workflow_history(
        FakeRegistry::single("kiro", backend.clone()),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
        None,
        std::collections::HashMap::new(),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        None,
        None,
        None,
        Ok(history.clone()),
    );
    let server = Arc::new(InboundServer::from_coordinator(
        coordinator,
        Arc::new(AlwaysKiro),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ));
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let response = router(server)
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": identity.execution_id.as_str(),
                "message": {
                    "taskId": identity.execution_id.as_str(),
                    "contextId": "r2f0b-unary-v1",
                    "text": "private prompt sentinel",
                    "metadata": {
                        "a2a-bridge.execution_id": identity.execution_id.as_str(),
                        "a2a-bridge.attempt_id": identity.attempt_id.as_str()
                    }
                }
            }),
        ))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert!(body.get("error").is_none(), "{body}");

    let row = history
        .attempt(&identity.attempt_id)
        .await
        .unwrap()
        .expect("real unary attempt exists");
    let terminal = row.terminal.expect("real unary attempt terminalized");
    assert!(backend.saw_binding.load(Ordering::SeqCst));
    assert_eq!(terminal.terminal_evidence_capability, "v1");
    assert_eq!(terminal.producer_terminal, "completed");
    assert_eq!(terminal.final_message, "nonempty");
    assert_eq!(terminal.outcome, "completed");
    let tally = history
        .activity_tally(&identity.attempt_id)
        .await
        .unwrap()
        .expect("activity enrichment persisted");
    assert!(tally.meaningful_progress > 0);

    let encoded = serde_json::to_string(&(terminal, tally)).unwrap();
    for private in [
        "private prompt sentinel",
        "native-unary-1",
        identity.attempt_id.as_str(),
    ] {
        assert!(!encoded.contains(private), "activity leaked {private:?}");
    }

    let unsupported_history =
        Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let coordinator = coordinator_over_with_workflow_history(
        FakeRegistry::single("kiro", FakeBackend::new()),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
        None,
        std::collections::HashMap::new(),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        None,
        None,
        None,
        Ok(unsupported_history.clone()),
    );
    let server = Arc::new(InboundServer::from_coordinator(
        coordinator,
        Arc::new(AlwaysKiro),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ));
    let unsupported_identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let response = router(server)
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": unsupported_identity.execution_id.as_str(),
                "message": {
                    "taskId": unsupported_identity.execution_id.as_str(),
                    "text": "ping",
                    "metadata": {
                        "a2a-bridge.execution_id": unsupported_identity.execution_id.as_str(),
                        "a2a-bridge.attempt_id": unsupported_identity.attempt_id.as_str()
                    }
                }
            }),
        ))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert!(body.get("error").is_none(), "{body}");
    assert_eq!(
        body["result"]["task"]["state"], "TASK_STATE_COMPLETED",
        "unsupported legacy success must retain its public completed state"
    );
    let terminal = unsupported_history
        .attempt(&unsupported_identity.attempt_id)
        .await
        .unwrap()
        .unwrap()
        .terminal
        .unwrap();
    assert_eq!(terminal.terminal_evidence_capability, "unsupported");
    assert_eq!(terminal.producer_terminal, "unknown");
    assert_eq!(terminal.final_message, "unknown");
}

#[tokio::test]
async fn r2f0b_real_unary_projects_resolved_v1_failure_state() {
    let backend = UnaryEvidenceBackend::without_evidence();
    let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let coordinator = coordinator_over_with_workflow_history(
        FakeRegistry::single("kiro", backend.clone()),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
        None,
        std::collections::HashMap::new(),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        None,
        None,
        None,
        Ok(history.clone()),
    );
    let server = Arc::new(InboundServer::from_coordinator(
        coordinator,
        Arc::new(AlwaysKiro),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ));
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let response = router(server)
        .oneshot(raw_post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": identity.execution_id.as_str(),
                "message": {
                    "taskId": identity.execution_id.as_str(),
                    "contextId": "r2f0b-unary-missing-v1",
                    "text": "provider-free missing evidence",
                    "metadata": {
                        "a2a-bridge.execution_id": identity.execution_id.as_str(),
                        "a2a-bridge.attempt_id": identity.attempt_id.as_str()
                    }
                }
            }),
        ))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&body_string(response).await).unwrap();

    assert!(body.get("error").is_none(), "{body}");
    assert_eq!(
        body["result"]["task"]["state"], "TASK_STATE_FAILED",
        "the A2A response must not retain the legacy completed state"
    );
    assert!(backend.saw_binding.load(Ordering::SeqCst));
    let terminal = history
        .attempt(&identity.attempt_id)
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
async fn r2f0b_real_unary_counts_only_genuine_provider_message_deltas() {
    for (deltas, replay_last_advance, expected_progress) in [
        (Vec::<String>::new(), false, 2),
        (vec!["first".to_owned(), String::new()], true, 3),
        (
            vec!["first".to_owned(), String::new(), "second".to_owned()],
            true,
            4,
        ),
    ] {
        let backend = Arc::new(UnaryProgressBackend {
            deltas,
            replay_last_advance,
        });
        let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
        let coordinator = coordinator_over_with_workflow_history(
            FakeRegistry::single("kiro", backend),
            Arc::new(FakeStore::default()),
            Arc::new(AutoApprove),
            None,
            std::collections::HashMap::new(),
            Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
            None,
            None,
            None,
            Ok(history.clone()),
        );
        let server = Arc::new(InboundServer::from_coordinator(
            coordinator,
            Arc::new(AlwaysKiro),
            Arc::new(AlwaysGrant),
            "http://localhost:8080",
            Arc::new(NoDelegation),
            "kiro",
        ));
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let response = router(server)
            .oneshot(raw_post_request(
                methods::SEND_MESSAGE,
                json!({
                    "taskId": identity.execution_id.as_str(),
                    "message": {
                        "taskId": identity.execution_id.as_str(),
                        "text": "private progress prompt",
                        "metadata": {
                            "a2a-bridge.execution_id": identity.execution_id.as_str(),
                            "a2a-bridge.attempt_id": identity.attempt_id.as_str()
                        }
                    }
                }),
            ))
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert!(body.get("error").is_none(), "{body}");

        let tally = history
            .activity_tally(&identity.attempt_id)
            .await
            .unwrap()
            .expect("real unary activity persisted");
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
async fn direct_unary_and_streaming_thread_resolution_observer_into_prompt() {
    let (server, registry, backend) =
        build_observer_path_server(Arc::new(AlwaysKiro), Arc::new(NoDelegation), false);

    let unary = router(server.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "taskId": "observer-unary", "message": { "text": "unary" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(unary.status(), StatusCode::OK);
    let unary_body = body_string(unary).await;
    assert!(unary_body.contains("observed"), "{unary_body}");

    let streaming = router(server)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "taskId": "observer-streaming", "message": { "text": "streaming" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(streaming.status(), StatusCode::OK);
    let streaming_body = body_string(streaming).await;
    assert!(streaming_body.contains("observed"), "{streaming_body}");

    let resolutions = registry.resolutions.lock().unwrap();
    let prompts = backend.prompts.lock().unwrap();
    assert_eq!(resolutions.len(), 2);
    assert_eq!(prompts.len(), 2);
    for index in 0..2 {
        assert!(Arc::ptr_eq(&resolutions[index], &prompts[index]));
    }
    assert!(
        !Arc::ptr_eq(&resolutions[0], &resolutions[1]),
        "each inbound operation owns a fresh observer"
    );
}

#[tokio::test]
async fn warm_unary_and_streaming_thread_checkout_observer_into_prompt() {
    let (server, registry, backend) =
        build_observer_path_server(Arc::new(AlwaysKiro), Arc::new(NoDelegation), false);

    let unary = router(server.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({
                "taskId": "observer-warm-unary-task",
                "message": {
                    "contextId": "observer-warm-unary",
                    "text": "unary"
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(unary.status(), StatusCode::OK);
    let unary_body = body_string(unary).await;
    assert!(unary_body.contains("observed"), "{unary_body}");

    let streaming = router(server)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({
                "taskId": "observer-warm-streaming-task",
                "message": {
                    "contextId": "observer-warm-streaming",
                    "text": "streaming"
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(streaming.status(), StatusCode::OK);
    let streaming_body = body_string(streaming).await;
    assert!(streaming_body.contains("observed"), "{streaming_body}");

    let resolutions = registry.resolutions.lock().unwrap();
    let prompts = backend.prompts.lock().unwrap();
    assert_eq!(resolutions.len(), 2);
    assert_eq!(prompts.len(), 2);
    for index in 0..2 {
        assert!(Arc::ptr_eq(&resolutions[index], &prompts[index]));
    }
    assert!(!Arc::ptr_eq(&resolutions[0], &resolutions[1]));
}

#[tokio::test]
async fn direct_unary_and_streaming_observe_resolution_failure_before_prompt() {
    let (server, registry, backend) =
        build_observer_path_server(Arc::new(AlwaysKiro), Arc::new(NoDelegation), true);

    let unary = router(server.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "taskId": "observer-fail-unary", "message": { "text": "unary" } }),
            "1.0",
        ))
        .await
        .unwrap();
    let unary_body = body_string(unary).await;
    assert!(unary_body.contains("unknown agent"), "{unary_body}");

    let streaming = router(server)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "taskId": "observer-fail-streaming", "message": { "text": "streaming" } }),
            "1.0",
        ))
        .await
        .unwrap();
    let streaming_body = body_string(streaming).await;
    assert!(streaming_body.contains("unknown agent"), "{streaming_body}");

    assert_eq!(registry.resolutions.lock().unwrap().len(), 2);
    assert!(
        backend.prompts.lock().unwrap().is_empty(),
        "translator/prompt must not begin after resolution failure"
    );
}

#[tokio::test]
async fn unary_send_message_returns_full_multichunk_artifact() {
    let srv = build(
        MultiChunkBackend::new(vec!["AL", "PHA"], "end_turn"),
        Arc::new(AlwaysGrant),
    );
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["artifact"]["text"], "ALPHA");
    assert!(
        v["result"].get("artifacts").is_none(),
        "single-source unary shape must remain unchanged: {body}"
    );
}

#[tokio::test]
async fn unary_send_message_large_output_preserves_artifact_and_status_chunks() {
    // Local unary responses intentionally carry a large output TWICE today:
    // once as the full `artifact.text` and once split across `status` chunks
    // capped at 1200 chars each. This duplication is accepted for today's
    // unary response shape (no public shape change in this slice).
    let expected = "x".repeat(3_001);
    let srv = build(
        MultiChunkBackend::new(vec![expected.as_str()], "end_turn"),
        Arc::new(AlwaysGrant),
    );
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v.get("error").is_none(), "expected no error: {body}");
    assert_eq!(v["result"]["task"]["state"], "TASK_STATE_COMPLETED");
    assert!(v["result"]["task"]["id"].is_string());
    assert_eq!(v["result"]["artifact"]["text"], expected);
    let status = v["result"]["status"]
        .as_array()
        .expect("status array")
        .clone();
    assert_eq!(status.len(), 3, "status chunks: {status:?}");
    let joined: String = status
        .iter()
        .map(|c| c.as_str().expect("status chunk is a string"))
        .collect::<Vec<_>>()
        .join("");
    assert!(
        status.iter().all(|c| c.as_str().unwrap().len() <= 1200),
        "status chunks: {status:?}"
    );
    assert_eq!(joined, expected);
    assert!(
        v["result"].get("artifacts").is_none(),
        "single-source unary shape must remain unchanged: {body}"
    );
}

#[tokio::test]
async fn unary_send_message_rejects_clean_eof_without_done() {
    let srv = build(NoDoneBackend::new(vec!["AL", "PHA"]), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], JSONRPC_INTERNAL);
    assert_eq!(v["error"]["message"], "protocol missing terminal event");
    assert!(
        v.get("result").is_none(),
        "clean EOF cannot synthesize success: {body}"
    );
}

#[tokio::test]
async fn unary_send_message_no_text_done_returns_stop_reason_as_artifact() {
    let srv = build(
        MultiChunkBackend::new(vec![], "ran_out_of_turns"),
        Arc::new(AlwaysGrant),
    );
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v.get("error").is_none(), "expected no error: {body}");
    assert_eq!(v["result"]["task"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(v["result"]["artifact"]["text"], "ran_out_of_turns");
    assert_eq!(v["result"]["status"], json!([]));
    assert!(
        v["result"].get("artifacts").is_none(),
        "single-source unary shape must remain unchanged: {body}"
    );
}

#[tokio::test]
async fn get_task_returns_state_stub() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::GET_TASK,
            json!({ "taskId": "task-9" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["task"]["id"], "task-9");
    assert!(v["result"]["task"]["state"].is_string());
}

#[tokio::test]
async fn unknown_method_is_method_not_found() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request("Bogus", json!({}), "1.0"))
        .await
        .unwrap();
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], JSONRPC_METHOD_NOT_FOUND);
}

// ---- Task 7: skill metadata + real Part.text extraction ----

#[test]
fn skill_metadata_parsed_into_taskmeta() {
    let p = serde_json::json!({"message":{"metadata":{"a2a-bridge.skill":"delegate"}}});
    assert_eq!(
        task_meta_from_params(&p).unwrap().skill.as_deref(),
        Some("delegate")
    );
}

#[test]
fn no_skill_metadata_is_none() {
    let p = serde_json::json!({"message":{"text":"hi"}});
    assert_eq!(task_meta_from_params(&p).unwrap().skill, None);
}

#[test]
fn context_id_parsed_from_field_and_metadata() {
    let v = serde_json::json!({ "message": { "contextId": "c-1", "text": "hi" } });
    assert_eq!(context_id_from_params(&v).unwrap().unwrap().as_str(), "c-1");
    let v2 = serde_json::json!({ "message": { "metadata": { "a2a-bridge.context": "c-2" }, "text": "hi" } });
    assert_eq!(
        context_id_from_params(&v2).unwrap().unwrap().as_str(),
        "c-2"
    );
    assert!(
        context_id_from_params(&serde_json::json!({ "message": { "text": "hi" } }))
            .unwrap()
            .is_none()
    );
}

#[test]
fn task_id_accepts_standard_id_field() {
    let v = serde_json::json!({ "id": "t-9", "message": { "text": "hi" } });
    assert_eq!(task_id_from_params(&v).unwrap().as_str(), "t-9");
}

#[test]
fn context_id_rejected_on_delegate_route() {
    let srv = build_delegate(
        FakeBackend::new(),
        Arc::new(FakeStore::default()),
        Arc::new(NoDelegation),
    );
    let params = serde_json::json!({
        "message": {
            "contextId": "c-1",
            "text": "hi",
            "metadata": { "a2a-bridge.skill": "delegate" }
        }
    });

    match srv.gate(&HeaderMap::new(), &params) {
        Err(BridgeError::InvalidRequest {
            field: "contextId is not supported for this route",
        }) => {}
        Err(other) => panic!("expected contextId Local-only rejection, got: {other:?}"),
        Ok(_) => panic!("expected contextId Local-only rejection, got Ok"),
    }
}

struct WorkflowOnlyRoute;
impl RouteDecision for WorkflowOnlyRoute {
    fn route_before_default(&self, t: &TaskMeta) -> Result<Option<RouteTarget>, BridgeError> {
        self.route(t).map(Some)
    }

    fn route(&self, _t: &TaskMeta) -> Result<RouteTarget, BridgeError> {
        Ok(RouteTarget::Workflow(bridge_core::ids::WorkflowId::parse(
            "code-review",
        )?))
    }
}

fn build_workflow_route(store: Arc<FakeStore>) -> Arc<InboundServer> {
    let coord = test_coordinator(
        FakeRegistry::single("kiro", Arc::new(PanicBackend)),
        store,
        Arc::new(AutoApprove),
    );
    Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(WorkflowOnlyRoute),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ))
}

#[tokio::test]
async fn workflow_stream_missing_identity_refuses_before_session_or_provider() {
    let store = Arc::new(FakeStore::default());
    let srv = build_workflow_route(store.clone());
    let resp = router(srv)
        .oneshot(raw_post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({
                "message": {
                    "text": typed_code_review_input(),
                    "metadata": { "a2a-bridge.skill": "code-review" }
                }
            }),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(body["error"]["data"]["pre_effect"], true);
    assert_eq!(body["error"]["data"]["execution_id"], Value::Null);
    assert_eq!(body["error"]["data"]["attempt_id"], Value::Null);
    assert!(
        store.map.lock().unwrap().is_empty(),
        "identity refusal must precede SessionStore::put"
    );
}

fn typed_code_review_input() -> &'static str {
    "---\ntask-type: code-review\n---\n# Review task\n\n## Description\nReview the change.\n\n## Acceptance Criteria\n- Report findings\n"
}

#[test]
fn workflow_route_rejects_untyped_input_local_route_exempt() {
    let workflow_srv = build_workflow_route(Arc::new(FakeStore::default()));
    let workflow_params = serde_json::json!({
        "message": {
            "text": "bare workflow request",
            "metadata": { "a2a-bridge.skill": "code-review" }
        }
    });

    match workflow_srv.gate(&HeaderMap::new(), &workflow_params) {
        Err(BridgeError::TaskSpecInvalid { .. }) => {}
        Err(other) => panic!("expected TaskSpecInvalid, got: {other:?}"),
        Ok(_) => panic!("expected TaskSpecInvalid, got Ok"),
    }

    let local_srv = build(Arc::new(PanicBackend), Arc::new(AlwaysGrant));
    let local_params = serde_json::json!({
        "message": {
            "text": "bare conversational request"
        }
    });
    let routed = local_srv
        .gate(&HeaderMap::new(), &local_params)
        .expect("local conversational route is exempt from task-spec gate");
    assert!(matches!(routed.target, RouteTarget::Local(_)));
}

#[test]
fn gate_allows_contextid_on_workflow_streaming() {
    let srv = build_workflow_route(Arc::new(FakeStore::default()));
    let params = serde_json::json!({
        "message": {
            "contextId": "c-1",
            "text": typed_code_review_input(),
            "metadata": { "a2a-bridge.skill": "code-review" }
        }
    });

    let routed = srv
        .gate(&HeaderMap::new(), &params)
        .expect("workflow route must accept contextId at the shared gate");

    assert_eq!(routed.context_id.unwrap().as_str(), "c-1");
    assert!(matches!(routed.target, RouteTarget::Workflow(_)));
}

#[tokio::test]
async fn gate_rejects_unary_workflow_contextid() {
    let store = Arc::new(FakeStore::default());
    let srv = build_workflow_route(store.clone());
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            serde_json::json!({
                "message": {
                    "contextId": "c-1",
                    "text": typed_code_review_input(),
                    "metadata": { "a2a-bridge.skill": "code-review" }
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();

    let body: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert!(
        body.get("error").is_some(),
        "unary workflow+contextId must be rejected: {body}"
    );
    assert!(
        store.map.lock().unwrap().is_empty(),
        "unary workflow+contextId reject must happen before SessionStore::put"
    );
}

#[test]
fn gate_still_rejects_delegate_fanout_contextid() {
    let delegate = build_delegate(
        FakeBackend::new(),
        Arc::new(FakeStore::default()),
        Arc::new(NoDelegation),
    );
    let delegate_params = serde_json::json!({
        "message": {
            "contextId": "c-1",
            "text": "hi",
            "metadata": { "a2a-bridge.skill": "delegate" }
        }
    });
    assert!(matches!(
        delegate.gate(&HeaderMap::new(), &delegate_params),
        Err(BridgeError::InvalidRequest {
            field: "contextId is not supported for this route"
        })
    ));

    let fanout = build_fanout(
        FakeBackend::new(),
        Arc::new(FakeStore::default()),
        Arc::new(NoDelegation),
    );
    let fanout_params = serde_json::json!({
        "message": {
            "contextId": "c-1",
            "text": "hi",
            "metadata": { "a2a-bridge.skill": "fan-out" }
        }
    });
    assert!(matches!(
        fanout.gate(&HeaderMap::new(), &fanout_params),
        Err(BridgeError::InvalidRequest {
            field: "contextId is not supported for this route"
        })
    ));
}

#[test]
fn gate_parses_valid_traceparent_and_prompt_id() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let mut headers = HeaderMap::new();
    headers.insert(
        "traceparent",
        HeaderValue::from_static("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
    );
    let params = json!({
        "message": {
            "text": "hello",
            "metadata": {
                "a2a-bridge.prompt_id": "eval/prompt-a"
            }
        }
    });
    let routed = srv.gate(&headers, &params).unwrap();
    assert_eq!(routed.prompt_id.as_deref(), Some("eval/prompt-a"));
    assert_eq!(
        routed.traceparent.unwrap().to_header_value(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    );
}

#[test]
fn gate_ignores_malformed_traceparent() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let mut headers = HeaderMap::new();
    headers.insert("traceparent", HeaderValue::from_static("bad"));
    let params = json!({"message": {"text": "hello"}});
    let routed = srv.gate(&headers, &params).unwrap();
    assert_eq!(routed.traceparent, None);
}

// ---- Task 9: task_meta_from_params reads agent + overrides ----

#[test]
fn task_meta_reads_agent_and_overrides() {
    let p = serde_json::json!({
        "message": {
            "metadata": {
                "a2a-bridge.agent": "codex",
                "a2a-bridge.model": "gpt-5.5",
                "a2a-bridge.effort": "high",
                "a2a-bridge.mode": "read-only"
            }
        }
    });
    let meta = task_meta_from_params(&p).unwrap();
    assert_eq!(meta.agent.as_ref().map(|a| a.as_str()), Some("codex"));
    let ov = meta.overrides.as_ref().expect("overrides should be Some");
    assert_eq!(ov.model.as_deref(), Some("gpt-5.5"));
    assert_eq!(ov.effort, Some(bridge_core::domain::Effort::High));
    assert_eq!(ov.mode.as_deref(), Some("read-only"));
}

#[test]
fn task_meta_accepts_xhigh_effort() {
    let p = serde_json::json!({
        "message": {
            "metadata": {
                "a2a-bridge.effort": "xhigh"
            }
        }
    });
    let meta = task_meta_from_params(&p).unwrap();
    let ov = meta.overrides.as_ref().expect("overrides should be Some");
    assert_eq!(ov.effort, Some(bridge_core::domain::Effort::Xhigh));
}

#[test]
fn task_meta_invalid_effort_returns_err() {
    let p = serde_json::json!({
        "message": {
            "metadata": {
                "a2a-bridge.effort": "bogus"
            }
        }
    });
    match task_meta_from_params(&p) {
        Err(BridgeError::InvalidRequest { field: "effort" }) => {}
        other => panic!("expected InvalidRequest{{field:\"effort\"}}, got: {other:?}"),
    }
}

#[test]
fn task_meta_empty_agent_returns_err() {
    let p = serde_json::json!({
        "message": {
            "metadata": {
                "a2a-bridge.agent": ""
            }
        }
    });
    match task_meta_from_params(&p) {
        Err(BridgeError::InvalidRequest { .. }) => {}
        other => panic!("expected InvalidRequest, got: {other:?}"),
    }
}

#[test]
fn task_meta_absent_agent_is_none() {
    // Absent `a2a-bridge.agent` key → agent field is None (default falls through at route time).
    let p = serde_json::json!({"message":{"metadata":{"a2a-bridge.skill":"delegate"}}});
    let meta = task_meta_from_params(&p).unwrap();
    assert!(meta.agent.is_none());
}

#[test]
fn parts_from_message_text() {
    let p = serde_json::json!({"message":{"text":"PING"}});
    let v = parts_from_params(&p);
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].text, "PING");
}

#[test]
fn parts_from_a2a_parts_array() {
    let p = serde_json::json!({"message":{"parts":[{"text":"A"},{"text":"B"}]}});
    let v = parts_from_params(&p);
    assert_eq!(
        v.iter().map(|x| x.text.clone()).collect::<Vec<_>>(),
        vec!["A", "B"]
    );
}

// ---- H2: kind-aware part extraction ----

#[test]
fn parts_skips_non_text_kinds() {
    // A standard A2A message: text parts contribute; data/file parts do not
    // (and a data part's stray `text` field must NOT be misread as a prompt).
    let p = serde_json::json!({"message":{"parts":[
        {"kind":"text","text":"hello"},
        {"kind":"data","data":{"x":1},"text":"should-be-ignored"},
        {"kind":"file","file":{"name":"f"}},
        {"text":"kind-absent-is-lenient-text"},
    ]}});
    let v: Vec<String> = parts_from_params(&p).into_iter().map(|x| x.text).collect();
    assert_eq!(v, vec!["hello", "kind-absent-is-lenient-text"]);
}

#[test]
fn parts_only_non_text_is_empty() {
    let p = serde_json::json!({"message":{"parts":[{"kind":"data","data":{"x":1}}]}});
    assert!(parts_from_params(&p).is_empty());
}

#[test]
fn parts_blank_text_is_dropped() {
    // Whitespace-only / empty text is not content (would otherwise dispatch a
    // textless prompt). Covers the PoC-codex finding.
    assert!(parts_from_params(&serde_json::json!({"message":{"text":"   "}})).is_empty());
    assert!(parts_from_params(&serde_json::json!({"message":{"parts":[{"text":""}]}})).is_empty());
    // and a blank part among real ones is dropped, not kept.
    let p = serde_json::json!({"message":{"parts":[{"text":"  "},{"text":"real"}]}});
    let v: Vec<String> = parts_from_params(&p).into_iter().map(|x| x.text).collect();
    assert_eq!(v, vec!["real"]);
}

#[test]
fn parts_array_without_text_falls_through_to_message_text() {
    // A parts array of only non-text parts must NOT suppress message.text
    // (the self-hosted review's MAJOR 3).
    let p = serde_json::json!({"message":{"parts":[{"kind":"file","file":{"name":"f"}}],"text":"summarize"}});
    let v: Vec<String> = parts_from_params(&p).into_iter().map(|x| x.text).collect();
    assert_eq!(v, vec!["summarize"]);
}

#[tokio::test]
async fn send_message_data_only_parts_returns_invalid_request() {
    // Routed end-to-end: a data-only message is rejected, not dispatched.
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "parts": [{"kind":"data","data":{"x":1}}] } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn streaming_message_empty_text_rejected_before_sse() {
    // H1 covers the STREAMING path too (both unary + stream go through gate()).
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "   " } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

// ---- H1: empty/textless message is rejected (not dispatched empty) ----

#[tokio::test]
async fn send_message_with_no_text_returns_invalid_request() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "parts": [] } }),
            "1.0",
        ))
        .await
        .unwrap();
    // A request-level rejection (not a dispatched empty prompt to the agent).
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    let msg = v["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("no text content"),
        "expected a 'no text content' error, got: {msg}"
    );
}

// ---- Task 9: delegate route + consolidated cancel ----

#[tokio::test]
async fn delegate_skill_streams_peer_artifact() {
    let deleg = FakeDelegation::new(
        vec![Ok(Event::status("work")), Ok(Event::artifact("DONE"))],
        Some("p1"),
    );
    let srv = build_delegate(FakeBackend::new(), Arc::new(FakeStore::default()), deleg);
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(
        body.contains("artifact-update") && body.contains("DONE"),
        "SSE body should carry the peer artifact: {body}"
    );
    let payloads = sse_data_payloads(&body);
    // Final frame: terminal statusUpdate(Completed) synthesized by the delegate producer.
    let last = payloads.last().expect("at least one SSE data payload");
    let sr: a2a::StreamResponse = serde_json::from_str(last)
        .unwrap_or_else(|e| panic!("final frame must parse as StreamResponse: {e}: {last}"));
    assert!(
        matches!(
            &sr,
            a2a::StreamResponse::StatusUpdate(e)
                if e.status.state == a2a::TaskState::Completed
        ),
        "final frame must be terminal statusUpdate(Completed): {last}"
    );
    // Penultimate: the ArtifactUpdate from the peer.
    let penultimate = &payloads[payloads.len() - 2];
    let sr2: a2a::StreamResponse = serde_json::from_str(penultimate)
        .unwrap_or_else(|e| panic!("penultimate frame must parse as StreamResponse: {e}"));
    assert!(
        matches!(sr2, a2a::StreamResponse::ArtifactUpdate(_)),
        "penultimate frame must be ArtifactUpdate: {penultimate}"
    );
}

#[tokio::test]
async fn delegate_route_never_touches_local_backend() {
    // PanicBackend would panic in prompt if the local path were taken.
    let deleg = FakeDelegation::new(vec![Ok(Event::artifact("DONE"))], Some("p1"));
    let srv = build_delegate(
        Arc::new(PanicBackend),
        Arc::new(FakeStore::default()),
        deleg,
    );
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(body.contains("DONE"), "delegate must complete: {body}");
}

/// A delegation port that records every call; none is expected.
#[derive(Default)]
struct CountingDelegation(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl DelegationPort for CountingDelegation {
    async fn delegate(
        &self,
        _auth: &AuthContext,
        _local: &TaskId,
        _parts: Vec<Part>,
    ) -> Result<Delegation, BridgeError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(BridgeError::UpstreamA2aError)
    }
    async fn cancel(&self, _peer: &PeerTaskId) -> Result<(), BridgeError> {
        Ok(())
    }
}

/// `a2a-bridge.fork_from` names a local session. A route that would hand the message to a peer
/// (delegate, fan-out) or to a workflow is refused with a stable reason before anything is
/// dispatched, so the key can never be forwarded (delegation sends no request metadata at all).
#[tokio::test]
async fn fork_from_on_a_peer_route_is_refused_and_never_reaches_the_peer() {
    // (Fan-out and workflow routes take the same gate; this harness routes only `delegate`.)
    for skill in ["delegate"] {
        for method in [methods::SEND_MESSAGE, methods::SEND_STREAMING_MESSAGE] {
            let delegation = Arc::new(CountingDelegation::default());
            let srv = build_delegate(
                Arc::new(PanicBackend),
                Arc::new(FakeStore::default()),
                delegation.clone(),
            );
            let resp = router(srv)
                .oneshot(post_request(
                    method,
                    json!({ "message": {
                        "text": "go",
                        "contextId": "child",
                        "metadata": {
                            "a2a-bridge.skill": skill,
                            "a2a-bridge.fork_from": "source",
                        }
                    }}),
                    "1.0",
                ))
                .await
                .unwrap();
            let body: Value = serde_json::from_str(&body_string(resp).await).unwrap();
            assert_eq!(
                body["error"]["data"]["reason"], "fork_backend_unsupported",
                "{skill} {method}: {body}"
            );
            assert_eq!(
                delegation.0.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{skill} {method}: the refusal precedes any delegation"
            );
        }
    }
}

#[test]
fn fork_from_must_be_a_valid_context_id() {
    let params = |value: Value| json!({"message": {"metadata": {"a2a-bridge.fork_from": value}}});
    assert_eq!(fork_from_params(&json!({"message": {}})).unwrap(), None);
    assert_eq!(
        fork_from_params(&params(json!("src"))).unwrap(),
        Some(ContextId::parse("src").unwrap())
    );
    for bad in [json!(7), json!(""), json!(null)] {
        assert!(
            matches!(
                fork_from_params(&params(bad.clone())),
                Err(BridgeError::InvalidRequest {
                    field: "a2a-bridge.fork_from"
                })
            ),
            "{bad}"
        );
    }
}

#[test]
fn a_refused_fork_carries_its_reason_on_the_wire() {
    use axum::body::to_bytes;
    let response = bridge_err_to_jsonrpc(
        json!(1),
        &BridgeError::ForkRefused {
            reason: ForkRefusal::SourceBusy,
        },
    );
    let bytes = futures::executor::block_on(to_bytes(response.into_body(), usize::MAX)).unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert_eq!(body["error"]["data"]["reason"], "fork_source_busy");
    assert_eq!(body["error"]["message"], "fork refused: fork_source_busy");
}

#[test]
fn a_cwd_outside_the_root_is_distinct_from_a_malformed_one() {
    let params = |cwd: &str| json!({"message": {"metadata": {"a2a-bridge.cwd": cwd}}});
    assert!(cwd_escapes_root(&params("/etc"), Some("/work")));
    assert!(!cwd_escapes_root(&params("/work/repo"), Some("/work")));
    assert!(!cwd_escapes_root(&params("relative"), Some("/work")));
    assert!(!cwd_escapes_root(&params("/etc"), None));
}

#[tokio::test]
async fn inbound_cancel_task_cancels_peer() {
    // S2b: after a delegate stream persists local->peer, CancelTask cancels the peer.
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let deleg = FakeDelegation::new(vec![Ok(Event::artifact("DONE"))], Some("p1"));
    let recorded = deleg.cancels();
    let srv = build_delegate(FakeBackend::new(), store.clone(), deleg);

    // Drive the delegate stream to completion so local->peer is persisted.
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    let _ = body_string(resp).await;

    // The peer-task mapping must now be present (task-1 is the synthesized id).
    let local = TaskId::parse("task-1").unwrap();
    for _ in 0..200 {
        if store.peer_task_for(&local).await.unwrap().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        store.peer_task_for(&local).await.unwrap().is_some(),
        "local->peer mapping must be persisted after the delegate stream"
    );

    // POST CancelTask for the local task id.
    let resp = router(srv)
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "task-1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        recorded.lock().unwrap().iter().any(|c| c == "p1"),
        "inbound CancelTask must cancel the peer: {:?}",
        recorded.lock().unwrap()
    );
}

#[tokio::test]
async fn caller_disconnect_cancels_idle_peer() {
    // (b): idle peer (one event, then hangs). Drop the SSE receiver -> cancel("p1").
    let deleg = FakeDelegation::idle(vec![Ok(Event::status("work"))], Some("p1"));
    let recorded = deleg.cancels();
    let srv = build_delegate(FakeBackend::new(), Arc::new(FakeStore::default()), deleg);
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // Drop the response body (and its SSE receiver) -> caller disconnect.
    drop(resp);
    wait_until(|| recorded.lock().unwrap().iter().any(|c| c == "p1")).await;
    assert!(
        recorded.lock().unwrap().iter().any(|c| c == "p1"),
        "dropping an idle peer stream must cancel the peer: {:?}",
        recorded.lock().unwrap()
    );
}

#[tokio::test]
async fn early_cancel_before_peer_id_is_latched_then_applied() {
    // (c): request_cancel BEFORE the peer id is known; id appears after first event.
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let local = TaskId::parse("task-1").unwrap();
    // Latch the cancel before delegation runs.
    store.request_cancel(&local).await.unwrap();

    let deleg = FakeDelegation::late_peer(
        vec![Ok(Event::status("work")), Ok(Event::artifact("DONE"))],
        "p1",
    );
    let recorded = deleg.cancels();
    let srv = build_delegate(FakeBackend::new(), store.clone(), deleg);
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    let _ = body_string(resp).await;
    wait_until(|| recorded.lock().unwrap().iter().any(|c| c == "p1")).await;
    assert!(
        recorded.lock().unwrap().iter().any(|c| c == "p1"),
        "early-cancel latch must apply once the peer id appears: {:?}",
        recorded.lock().unwrap()
    );
}

#[tokio::test]
async fn inbound_cancel_on_active_delegated_stream_cancels_peer_exactly_once() {
    // Fix 1: an inbound CancelTask on an ACTIVE delegated stream must result in
    // exactly ONE upstream cancel("p1"), even though BOTH the cancel_task()
    // handler (direct POST) and the supervisor's poll_cancel_requested arm
    // would otherwise fire. The idle delegation keeps the supervisor alive,
    // and peer_initial=Some("p1") means the peer id is known immediately so
    // both paths can race to cancel.
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let deleg = FakeDelegation::idle(vec![Ok(Event::status("work"))], Some("p1"));
    let recorded = deleg.cancels();
    let srv = build_delegate(FakeBackend::new(), store.clone(), deleg);

    // Open the delegate stream (do NOT drop the response, so the supervisor
    // stays alive — tx.closed() never fires). The producer persists local->peer.
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Wait until local->peer is persisted (supervisor is running, peer known).
    let local = TaskId::parse("task-1").unwrap();
    for _ in 0..200 {
        if store.peer_task_for(&local).await.unwrap().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        store.peer_task_for(&local).await.unwrap().is_some(),
        "local->peer mapping must be persisted before CancelTask"
    );

    // POST CancelTask: cancel_task() POSTs directly AND latches request_cancel,
    // which wakes the supervisor's poll_cancel_requested arm. With the guard,
    // exactly one of them wins.
    let resp = router(srv)
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "task-1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Give the supervisor time to (try to) fire its own cancel.
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let calls: Vec<String> = recorded.lock().unwrap().clone();
    assert_eq!(
        calls.len(),
        1,
        "exactly one upstream cancel must be recorded, got: {calls:?}"
    );
    assert_eq!(calls[0], "p1");
}

#[tokio::test]
async fn unary_delegate_persists_local_to_peer() {
    // Fix 2: a unary SendMessage delegate must persist local->peer. The peer id
    // becomes Some("p1") only as the events stream is drained (late_peer), so
    // reading the watch before draining (today's bug) yields None.
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let deleg = FakeDelegation::late_peer_on_drain(vec![Ok(Event::artifact("DONE"))], "p1");
    let srv = build_delegate(FakeBackend::new(), store.clone(), deleg);

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;

    let local = TaskId::parse("task-1").unwrap();
    assert_eq!(
        store.peer_task_for(&local).await.unwrap(),
        Some(PeerTaskId("p1".into())),
        "unary delegate must persist local->peer after draining events"
    );
}

#[tokio::test]
async fn unary_delegate_status_only_completion_keeps_empty_artifact() {
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let deleg = FakeDelegation::new(vec![Ok(Event::status("PEER"))], Some("p1"));
    let srv = build_delegate(FakeBackend::new(), store, deleg);

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v.get("error").is_none(), "expected no error: {body}");
    assert_eq!(v["result"]["task"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(v["result"]["artifact"]["text"], "");
    assert_eq!(v["result"]["status"], json!(["PEER"]));
    assert!(
        v["result"].get("artifacts").is_none(),
        "delegate unary shape must remain unchanged: {body}"
    );
}

// ---- Task 2: single-source terminal synthesis ----

/// A fake backend that yields a Status then an Artifact then ends cleanly.
struct TerminalSynthBackend;
#[async_trait::async_trait]
impl AgentBackend for TerminalSynthBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let updates = vec![
            Ok(Update::Text("status-chunk".into())),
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

#[tokio::test]
async fn single_source_local_producer_appends_terminal_completed_frame() {
    let srv = build(Arc::new(TerminalSynthBackend), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let payloads = sse_data_payloads(&body);
    assert!(
        payloads.len() >= 2,
        "must have at least artifact + terminal: {body}"
    );

    // Final frame: terminal statusUpdate(Completed).
    let last: a2a::StreamResponse = serde_json::from_str(payloads.last().unwrap())
        .unwrap_or_else(|e| panic!("last data payload must parse as StreamResponse: {e}"));
    assert!(
        matches!(
            &last,
            a2a::StreamResponse::StatusUpdate(e) if e.status.state == a2a::TaskState::Completed
        ),
        "final frame must be terminal statusUpdate(Completed): {:?}",
        payloads.last()
    );

    // Penultimate frame: the artifact from the translator.
    let penultimate: a2a::StreamResponse = serde_json::from_str(&payloads[payloads.len() - 2])
        .unwrap_or_else(|e| panic!("penultimate payload must parse as StreamResponse: {e}"));
    assert!(
        matches!(penultimate, a2a::StreamResponse::ArtifactUpdate(_)),
        "penultimate frame must be ArtifactUpdate: {:?}",
        &payloads[payloads.len() - 2]
    );
}

/// Poll `cond` up to ~2s, sleeping briefly between checks. Panics on timeout.
async fn wait_until(mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("condition not met within budget");
}

// ---- Task 5b: explicit fan-out task-mode marker + unary fan-out Task shape ----

#[tokio::test]
async fn unary_fanout_returns_task_with_both_artifacts() {
    // FakeBackend yields Text("KA") + Done -> kiro artifact "KA".
    // FakeDelegation yields artifact("PA") -> peer artifact "PA".
    // RouteTarget::Fanout via FanoutSkillRoute("fan-out").
    // The unary response must be a JSON-RPC result whose result is an a2a::Task
    // with status.state==Completed and artifacts: [{name:"kiro", text:"KA"}, {name:"peer", text:"PA"}].
    struct KiroABackend;
    #[async_trait::async_trait]
    impl AgentBackend for KiroABackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let updates = vec![
                Ok(Update::Text("KA".into())),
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
    let deleg = FakeDelegation::new(vec![Ok(Event::artifact("PA"))], Some("p1"));
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_fanout(Arc::new(KiroABackend), store.clone(), deleg);

    let resp = router(srv)
        .oneshot(post_request(methods::SEND_MESSAGE, fanout_params(), "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("unary fanout response must be valid JSON: {e}: {body}"));
    // Must be a JSON-RPC success (no error).
    assert!(v.get("error").is_none(), "expected no error: {body}");
    let result = &v["result"];
    // The result IS the a2a::Task directly (contextId, id, status, artifacts).
    // result.status.state must be Completed.
    let state = result["status"]["state"].as_str().unwrap_or("");
    assert_eq!(
        state, "TASK_STATE_COMPLETED",
        "status.state must be 'TASK_STATE_COMPLETED': {body}"
    );
    // result.artifacts must have 2 entries.
    let artifacts = result["artifacts"]
        .as_array()
        .unwrap_or_else(|| panic!("result.artifacts must be an array: {body}"));
    assert_eq!(artifacts.len(), 2, "must have exactly 2 artifacts: {body}");
    // Check that there is one artifact named "kiro" with text "KA" and one named "peer" with text "PA".
    let names: Vec<&str> = artifacts
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    assert!(names.contains(&"kiro"), "must have kiro artifact: {body}");
    assert!(names.contains(&"peer"), "must have peer artifact: {body}");
    let kiro_art = artifacts.iter().find(|a| a["name"] == "kiro").unwrap();
    let kiro_text = kiro_art["parts"][0]["text"].as_str().unwrap_or("");
    assert_eq!(kiro_text, "KA", "kiro artifact text must be 'KA': {body}");
    let peer_art = artifacts.iter().find(|a| a["name"] == "peer").unwrap();
    let peer_text = peer_art["parts"][0]["text"].as_str().unwrap_or("");
    assert_eq!(peer_text, "PA", "peer artifact text must be 'PA': {body}");
    // Also verify is_fanout was set on the task in the store.
    let task_id = TaskId::parse("task-1").unwrap();
    assert!(
        store.is_fanout(&task_id).await.unwrap(),
        "store must mark task-1 as fanout after unary fanout dispatch"
    );
}

#[tokio::test]
async fn unary_fanout_kiro_artifact_carries_full_multichunk_text() {
    let deleg = FakeDelegation::new(vec![Ok(Event::artifact("PA"))], Some("p1"));
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_fanout(
        MultiChunkBackend::new(vec!["K", "A"], "end_turn"),
        store,
        deleg,
    );

    let resp = router(srv)
        .oneshot(post_request(methods::SEND_MESSAGE, fanout_params(), "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("unary fanout response must be valid JSON: {e}: {body}"));
    assert!(v.get("error").is_none(), "expected no error: {body}");
    assert_eq!(v["result"]["status"]["state"], "TASK_STATE_COMPLETED");
    let artifacts = v["result"]["artifacts"]
        .as_array()
        .unwrap_or_else(|| panic!("result.artifacts must be an array: {body}"));
    let kiro_art = artifacts
        .iter()
        .find(|a| a["name"] == "kiro")
        .unwrap_or_else(|| panic!("must have kiro artifact: {body}"));
    assert_eq!(
        kiro_art["parts"][0]["text"].as_str().unwrap_or(""),
        "KA",
        "kiro artifact text must be the full multi-delta text: {body}"
    );
}

/// A v1-capable local fan-out leg that records one genuine provider message
/// advance through the attempt telemetry port but never supplies a terminal
/// evidence envelope.
struct FanoutEvidenceBackend;

#[async_trait::async_trait]
impl AgentBackend for FanoutEvidenceBackend {
    async fn prompt(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        panic!("the fan-out local leg must use prompt_with_observers")
    }

    async fn prompt_with_observers(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        let _ = observers.activity.record(
            bridge_core::attempt_activity::AttemptPhase::Provider,
            bridge_core::attempt_activity::ActivityReason::MessageDelta,
            2,
        );
        Ok(Box::pin(tokio_stream::iter(vec![
            Ok(Update::Text("KA".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ])))
    }

    async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }

    fn terminal_evidence_capability(&self) -> bridge_core::terminal_evidence::EvidenceCapability {
        bridge_core::terminal_evidence::EvidenceCapability::V1
    }
}

/// The outbound request crossed its local dispatch boundary, then the
/// response path failed before a peer task/stream could be returned.
struct DispatchedThenFailedDelegation;

#[async_trait::async_trait]
impl DelegationPort for DispatchedThenFailedDelegation {
    async fn delegate(
        &self,
        _auth: &AuthContext,
        _local: &TaskId,
        _parts: Vec<Part>,
    ) -> Result<Delegation, BridgeError> {
        panic!("fan-out must use the observed outbound dispatch boundary")
    }

    async fn delegate_observed(
        &self,
        _auth: &AuthContext,
        _local: &TaskId,
        _parts: Vec<Part>,
        dispatched: bridge_core::ports::ProviderDispatchObserver,
    ) -> Result<Delegation, BridgeError> {
        dispatched();
        Err(BridgeError::UpstreamA2aError)
    }

    async fn cancel(&self, _peer_task: &PeerTaskId) -> Result<(), BridgeError> {
        Ok(())
    }
}

#[tokio::test]
async fn r2f0b_unary_fanout_terminal_records_truthful_multi_provider_evidence() {
    // Both provider legs are reached: the v1-capable local backend and the
    // peer. The durable direct terminal must record bounded per-leg counts
    // and keep attempt-level producer/final unknown — never a false
    // `unsupported`/`reached=0` row without local progress.
    let deleg = FakeDelegation::new(vec![Ok(Event::artifact("PA"))], Some("p1"));
    let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let observer = Arc::new(WorkflowLifecycleObserver::default());
    let srv = build_fanout_with_history(
        Arc::new(FanoutEvidenceBackend),
        history.clone(),
        observer,
        Arc::new(FanoutSkillRoute),
        deleg,
    );

    let resp = router(srv)
        .oneshot(post_request(methods::SEND_MESSAGE, fanout_params(), "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v.get("error").is_none(), "expected no error: {body}");
    assert_eq!(
        v["result"]["status"]["state"], "TASK_STATE_COMPLETED",
        "fan-out success policy is unchanged: {body}"
    );

    let rows = history.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(rows.len(), 1);
    let terminal = &rows[0].terminal;
    assert_eq!(terminal.outcome, "completed");
    assert_eq!(
        terminal.terminal_evidence_counts.reached, 2,
        "both provider legs were reached: {terminal:?}"
    );
    assert_eq!(
        terminal.terminal_evidence_counts.missing, 1,
        "the negotiated v1 local leg supplied no envelope: {terminal:?}"
    );
    assert_eq!(terminal.terminal_evidence_counts.valid, 0);
    assert_eq!(terminal.terminal_evidence_counts.invalid, 0);
    assert_eq!(
        terminal.terminal_evidence_capability, "unknown",
        "a multi-provider attempt cannot claim one adapter capability"
    );
    assert_eq!(terminal.producer_terminal, "unknown");
    assert_eq!(terminal.final_message, "unknown");
    assert!(!terminal.terminal_evidence_complete);

    let tally = history
        .activity_tally(&rows[0].reservation.identity.attempt_id)
        .await
        .unwrap()
        .expect("attempt tally recorded");
    assert!(
        tally.max_advance >= 2,
        "the local leg's provider progress must reach the attempt tally: {tally:?}"
    );
}

#[tokio::test]
async fn r2f0b_unary_fanout_single_reached_leg_projects_exact_evidence() {
    // Delegation fails before the peer leg opens, so exactly one provider
    // turn is reached; its exact v1 evidence contract applies: negotiated
    // v1 with no envelope is the bounded missing-evidence protocol failure.
    let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let observer = Arc::new(WorkflowLifecycleObserver::default());
    let srv = build_fanout_with_history(
        Arc::new(FanoutEvidenceBackend),
        history.clone(),
        observer,
        Arc::new(FanoutSkillRoute),
        Arc::new(NoDelegation),
    );

    let resp = router(srv)
        .oneshot(post_request(methods::SEND_MESSAGE, fanout_params(), "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v.get("error").is_none(), "expected no error: {body}");
    assert_eq!(
        v["result"]["status"]["state"], "TASK_STATE_FAILED",
        "single-leg v1 missing evidence resolves to the bounded protocol failure: {body}"
    );

    let rows = history.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(rows.len(), 1);
    let terminal = &rows[0].terminal;
    assert_eq!(terminal.outcome, "failed");
    assert_eq!(
        terminal.terminal_reason,
        "protocol_terminal_evidence_missing"
    );
    assert_eq!(terminal.terminal_evidence_capability, "v1");
    assert_eq!(terminal.terminal_evidence_version, "v1");
    assert_eq!(terminal.terminal_evidence_source, "none");
    assert!(!terminal.terminal_evidence_complete);
    assert_eq!(terminal.terminal_evidence_counts.reached, 1);
    assert_eq!(terminal.terminal_evidence_counts.missing, 1);
    assert_eq!(terminal.producer_terminal, "unknown");
    assert_eq!(terminal.final_message, "unknown");
}

#[tokio::test]
async fn r2f0b_unary_fanout_counts_peer_dispatched_before_response_loss() {
    let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let observer = Arc::new(WorkflowLifecycleObserver::default());
    let srv = build_fanout_with_history(
        Arc::new(FanoutEvidenceBackend),
        history.clone(),
        observer,
        Arc::new(FanoutSkillRoute),
        Arc::new(DispatchedThenFailedDelegation),
    );

    let resp = router(srv)
        .oneshot(post_request(methods::SEND_MESSAGE, fanout_params(), "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let value: Value = serde_json::from_str(&body).unwrap();
    assert!(value.get("error").is_none(), "expected task result: {body}");

    let rows = history.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(rows.len(), 1);
    let terminal = &rows[0].terminal;
    assert_eq!(
        terminal.terminal_evidence_counts.reached, 2,
        "the local turn and the dispatched peer request are both reached provider legs"
    );
    assert_eq!(terminal.terminal_evidence_counts.missing, 1);
    assert_eq!(terminal.terminal_evidence_capability, "unknown");
    assert!(!terminal.terminal_evidence_complete);
}

#[tokio::test]
async fn unary_single_source_response_unchanged() {
    // Regression: plain (non-fanout) unary SendMessage still returns the legacy shape.
    // The existing unary_send_message_returns_artifact test expects result.artifact.text == "PONG".
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    // Legacy shape: result.artifact.text, not result.task.artifacts.
    assert_eq!(
        v["result"]["artifact"]["text"], "PONG",
        "single-source unary shape unchanged: {body}"
    );
    // Must NOT have result.artifacts (that's only the fan-out shape).
    // In the legacy shape, result has "task" (with id+state), "artifact" (with text), "status".
    assert!(
        v["result"].get("artifacts").is_none(),
        "single-source must not have result.artifacts (fan-out only): {body}"
    );
}

// ---- Task 5a: fan-out streaming dispatch ----

/// Routes `skill=="fan-out"` to `Fanout`; `skill=="delegate"` to `Delegate`;
/// everything else to local kiro. Used only in fan-out tests.
struct FanoutSkillRoute;
impl RouteDecision for FanoutSkillRoute {
    fn route_before_default(&self, t: &TaskMeta) -> Result<Option<RouteTarget>, BridgeError> {
        self.route(t).map(Some)
    }

    fn route(&self, t: &TaskMeta) -> Result<RouteTarget, BridgeError> {
        match t.skill.as_deref() {
            Some("fan-out") => Ok(RouteTarget::Fanout),
            Some("delegate") => Ok(RouteTarget::Delegate),
            _ => Ok(RouteTarget::Local(AgentId::parse("kiro")?)),
        }
    }
}

struct FanoutBarrierBackend {
    configured: AtomicUsize,
    prompted: AtomicUsize,
    released: AtomicUsize,
    fail_config: bool,
    fail_release: bool,
}

#[async_trait::async_trait]
impl AgentBackend for FanoutBarrierBackend {
    async fn prompt(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        self.prompted.fetch_add(1, Ordering::SeqCst);
        Ok(Box::pin(tokio_stream::empty()))
    }

    async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }

    async fn configure_session(
        &self,
        _session: &SessionId,
        _spec: &SessionSpec,
    ) -> Result<(), BridgeError> {
        self.configured.fetch_add(1, Ordering::SeqCst);
        if self.fail_config {
            Err(BridgeError::StoreFailure)
        } else {
            Ok(())
        }
    }

    async fn release_session_checked(
        &self,
        _session: &SessionId,
    ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
        self.released.fetch_add(1, Ordering::SeqCst);
        if self.fail_release {
            Err(BridgeError::StoreFailure)
        } else {
            Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete)
        }
    }
}

#[derive(Default)]
struct PromptBarrierDelegation {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl DelegationPort for PromptBarrierDelegation {
    async fn delegate(
        &self,
        _auth: &AuthContext,
        _local: &TaskId,
        _parts: Vec<Part>,
    ) -> Result<Delegation, BridgeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(BridgeError::UpstreamA2aError)
    }

    async fn cancel(&self, _peer_task: &PeerTaskId) -> Result<(), BridgeError> {
        Ok(())
    }
}

#[derive(Default)]
struct FanoutPromptBarrierHistory {
    inner: bridge_core::workflow_history::MemoryWorkflowHistoryStore,
    mark_calls: AtomicUsize,
    terminal_calls: AtomicUsize,
    fail_terminal: AtomicBool,
}

#[async_trait::async_trait]
impl bridge_core::workflow_history::WorkflowHistoryStore for FanoutPromptBarrierHistory {
    async fn reserve(
        &self,
        row: &bridge_core::workflow_history::AttemptReservation,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        self.inner.reserve(row).await
    }

    async fn mark_prompt_acceptance(
        &self,
        _id: &bridge_core::ids::AttemptId,
        _acceptance: &str,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        self.mark_calls.fetch_add(1, Ordering::SeqCst);
        Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Io,
        ))
    }

    async fn terminalize(
        &self,
        id: &bridge_core::ids::AttemptId,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        if self.fail_terminal.load(Ordering::SeqCst) {
            return Err(bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::Io,
            ));
        }

        self.terminal_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.terminalize(id, terminal).await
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
struct WorkflowLifecycleObserver {
    started: AtomicUsize,
    finished: AtomicUsize,
    stopped: AtomicUsize,
}

impl bridge_core::ports::Observer for WorkflowLifecycleObserver {
    fn record(&self, _event: &bridge_core::ports::ObsEvent<'_>) {}

    fn record_workflow(&self, event: &bridge_core::ports::WorkflowObsEvent<'_>) {
        match event {
            bridge_core::ports::WorkflowObsEvent::Started { .. } => {
                self.started.fetch_add(1, Ordering::SeqCst);
            }
            bridge_core::ports::WorkflowObsEvent::Finished { .. } => {
                self.finished.fetch_add(1, Ordering::SeqCst);
            }
            bridge_core::ports::WorkflowObsEvent::Stopped { .. } => {
                self.stopped.fetch_add(1, Ordering::SeqCst);
            }
            bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { .. } => {}
        }
    }
}

/// Build a fan-out-capable server sharing backend, store, and delegation.
fn build_fanout(
    backend: Arc<dyn AgentBackend>,
    store: Arc<dyn SessionStore>,
    delegation: Arc<dyn DelegationPort>,
) -> Arc<InboundServer> {
    build_fanout_labeled(backend, store, delegation, "kiro")
}

/// Like [`build_fanout`] but with an explicit local-source label so a test can
/// assert the fan-out local source is labeled from config (e.g. `"codex"`).
fn build_fanout_labeled(
    backend: Arc<dyn AgentBackend>,
    store: Arc<dyn SessionStore>,
    delegation: Arc<dyn DelegationPort>,
    local_source_label: &str,
) -> Arc<InboundServer> {
    let coord = test_coordinator(
        FakeRegistry::single("kiro", backend),
        store,
        Arc::new(AutoApprove),
    );
    Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(FanoutSkillRoute),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        delegation,
        local_source_label.to_string(),
    ))
}

fn build_fanout_with_history(
    backend: Arc<dyn AgentBackend>,
    history: Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
    observer: Arc<dyn bridge_core::ports::Observer>,
    route: Arc<dyn RouteDecision>,
    delegation: Arc<dyn DelegationPort>,
) -> Arc<InboundServer> {
    let registry: Arc<dyn AgentRegistry> = FakeRegistry::single("kiro", backend);
    let coord = bridge_coordinator::Coordinator::new(
        Arc::new(crate::session_manager::SessionManager::new(
            registry.clone(),
            std::time::Duration::from_secs(60),
        )),
        None,
        Arc::new(std::collections::HashMap::new()),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
        registry,
        Arc::new(bridge_coordinator::clock::SystemClock),
        None,
        None,
        observer,
        3,
    )
    .with_workflow_history(Ok(history));
    Arc::new(InboundServer::from_coordinator(
        Arc::new(coord),
        route,
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        delegation,
        "kiro",
    ))
}

#[tokio::test]
async fn unary_fanout_prompt_barrier_releases_configured_session_and_records_cleanup() {
    for (fail_config, fail_release, expected_cleanup, expected_releases) in [
        (false, false, "complete", 1),
        (false, true, "failed", 1),
        (true, false, "not_needed", 0),
    ] {
        let backend = Arc::new(FanoutBarrierBackend {
            configured: AtomicUsize::new(0),
            prompted: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
            fail_config,
            fail_release,
        });
        let history = Arc::new(FanoutPromptBarrierHistory::default());
        let observer = Arc::new(WorkflowLifecycleObserver::default());
        let server = build_fanout_with_history(
            backend.clone(),
            history.clone(),
            observer.clone(),
            Arc::new(FanoutSkillRoute),
            Arc::new(NoDelegation),
        );

        let response = router(server)
            .oneshot(post_request(methods::SEND_MESSAGE, fanout_params(), "1.0"))
            .await
            .unwrap();
        let body = body_string(response).await;
        let value: Value = serde_json::from_str(&body).unwrap();
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("durable evidence unavailable: io"),
            "the prompt barrier error must remain primary: {body}"
        );
        assert_eq!(backend.configured.load(Ordering::SeqCst), 1);
        assert_eq!(
            backend.prompted.load(Ordering::SeqCst),
            0,
            "the provider source must remain unpolled"
        );
        assert_eq!(backend.released.load(Ordering::SeqCst), expected_releases);
        assert_eq!(history.mark_calls.load(Ordering::SeqCst), 1);
        assert_eq!(history.terminal_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.started.load(Ordering::SeqCst), 1);
        assert_eq!(observer.finished.load(Ordering::SeqCst), 1);
        assert_eq!(observer.stopped.load(Ordering::SeqCst), 0);

        let rows = history.completed_between(0, i64::MAX).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].reservation.surface,
            bridge_core::workflow_history::ExecutionSurface::DirectUnary
        );
        assert_eq!(rows[0].terminal.terminal_reason, "prompt_barrier_failed");
        assert_eq!(rows[0].terminal.prompt_acceptance, "unknown");
        assert_eq!(
            rows[0].terminal.cleanup_disposition, expected_cleanup,
            "cleanup must describe the checked release result"
        );
    }
}

#[tokio::test]
async fn unary_local_prompt_barrier_uses_real_dispatch_caller_and_settles_once() {
    let backend = Arc::new(FanoutBarrierBackend {
        configured: AtomicUsize::new(0),
        prompted: AtomicUsize::new(0),
        released: AtomicUsize::new(0),
        fail_config: false,
        fail_release: false,
    });
    let history = Arc::new(FanoutPromptBarrierHistory::default());
    let observer = Arc::new(WorkflowLifecycleObserver::default());
    let server = build_fanout_with_history(
        backend.clone(),
        history.clone(),
        observer.clone(),
        Arc::new(AlwaysKiro),
        Arc::new(NoDelegation),
    );

    let response = router(server)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({ "message": { "text": "go" } }),
            "1.0",
        ))
        .await
        .unwrap();
    let body = body_string(response).await;
    let value: Value = serde_json::from_str(&body).unwrap();
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("durable evidence unavailable: io"),
        "the production local caller must preserve the prompt barrier error: {body}"
    );
    assert_eq!(backend.configured.load(Ordering::SeqCst), 1);
    assert_eq!(backend.prompted.load(Ordering::SeqCst), 0);
    assert_eq!(history.mark_calls.load(Ordering::SeqCst), 1);
    assert_eq!(history.terminal_calls.load(Ordering::SeqCst), 1);
    assert_eq!(observer.started.load(Ordering::SeqCst), 1);
    assert_eq!(observer.finished.load(Ordering::SeqCst), 1);
    assert_eq!(observer.stopped.load(Ordering::SeqCst), 0);

    let rows = history.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].reservation.surface,
        bridge_core::workflow_history::ExecutionSurface::DirectUnary
    );
    assert_eq!(rows[0].terminal.terminal_reason, "prompt_barrier_failed");
    assert_eq!(rows[0].terminal.prompt_acceptance, "unknown");
    assert_eq!(rows[0].terminal.cleanup_disposition, "unknown");
}

#[tokio::test]
async fn unary_delegation_prompt_barrier_uses_real_dispatch_caller_and_settles_once() {
    let backend = Arc::new(FanoutBarrierBackend {
        configured: AtomicUsize::new(0),
        prompted: AtomicUsize::new(0),
        released: AtomicUsize::new(0),
        fail_config: false,
        fail_release: false,
    });
    let history = Arc::new(FanoutPromptBarrierHistory::default());
    let observer = Arc::new(WorkflowLifecycleObserver::default());
    let delegation = Arc::new(PromptBarrierDelegation::default());
    let server = build_fanout_with_history(
        backend.clone(),
        history.clone(),
        observer.clone(),
        Arc::new(SkillRoute),
        delegation.clone(),
    );

    let response = router(server)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            delegate_params(),
            "1.0",
        ))
        .await
        .unwrap();
    let body = body_string(response).await;
    let value: Value = serde_json::from_str(&body).unwrap();
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("durable evidence unavailable: io"),
        "the production delegation caller must preserve the prompt barrier error: {body}"
    );
    assert_eq!(delegation.calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.configured.load(Ordering::SeqCst), 0);
    assert_eq!(backend.prompted.load(Ordering::SeqCst), 0);
    assert_eq!(history.mark_calls.load(Ordering::SeqCst), 1);
    assert_eq!(history.terminal_calls.load(Ordering::SeqCst), 1);
    assert_eq!(observer.started.load(Ordering::SeqCst), 1);
    assert_eq!(observer.finished.load(Ordering::SeqCst), 1);
    assert_eq!(observer.stopped.load(Ordering::SeqCst), 0);

    let rows = history.completed_between(0, i64::MAX).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].reservation.surface,
        bridge_core::workflow_history::ExecutionSurface::DirectUnary
    );
    assert_eq!(rows[0].terminal.terminal_reason, "prompt_barrier_failed");
    assert_eq!(rows[0].terminal.prompt_acceptance, "unknown");
    assert_eq!(rows[0].terminal.cleanup_disposition, "not_needed");
}

fn fanout_params() -> Value {
    json!({ "message": {
        "text": "go",
        "metadata": { "a2a-bridge.skill": "fan-out" }
    }})
}

#[tokio::test]
async fn fanout_unary_and_streaming_thread_one_local_source_observer() {
    let delegation = FakeDelegation::new(vec![Ok(Event::artifact("peer"))], Some("peer-1"));
    let (server, registry, backend) =
        build_observer_path_server(Arc::new(FanoutSkillRoute), delegation, false);

    let unary = router(server.clone())
        .oneshot(post_request(methods::SEND_MESSAGE, fanout_params(), "1.0"))
        .await
        .unwrap();
    assert_eq!(unary.status(), StatusCode::OK);
    let unary_body = body_string(unary).await;
    assert!(unary_body.contains("observed"), "{unary_body}");

    let streaming = router(server)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            fanout_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(streaming.status(), StatusCode::OK);
    let streaming_body = body_string(streaming).await;
    assert!(streaming_body.contains("observed"), "{streaming_body}");

    let resolutions = registry.resolutions.lock().unwrap();
    let prompts = backend.prompts.lock().unwrap();
    assert_eq!(resolutions.len(), 2);
    assert_eq!(prompts.len(), 2);
    for index in 0..2 {
        assert!(Arc::ptr_eq(&resolutions[index], &prompts[index]));
    }
}

#[tokio::test]
async fn fanout_local_source_observes_resolution_failure_before_prompt() {
    let delegation = FakeDelegation::new(vec![Ok(Event::artifact("peer"))], Some("peer-1"));
    let (server, registry, backend) =
        build_observer_path_server(Arc::new(FanoutSkillRoute), delegation, true);

    let response = router(server)
        .oneshot(post_request(methods::SEND_MESSAGE, fanout_params(), "1.0"))
        .await
        .unwrap();
    let _ = body_string(response).await;

    assert_eq!(registry.resolutions.lock().unwrap().len(), 1);
    assert!(
        backend.prompts.lock().unwrap().is_empty(),
        "fan-out translator/prompt must not begin after resolution failure"
    );
}

#[tokio::test]
async fn local_kiro_source_drops_usage_events() {
    let source = local_kiro_source(
        "kiro".into(),
        Arc::new(UsageThenTextBackend),
        None,
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
        TaskId::parse("task-usage").unwrap(),
        SessionId::parse("session-usage").unwrap(),
        vec![Part { text: "go".into() }],
        direct_diagnostic_observer(),
        None,
        Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder),
        Arc::new(bridge_core::terminal_evidence::SharedTurnEvidence::unsupported()),
        TurnLivenessRequestV1::default(),
    );

    let out: Vec<Result<Event, BridgeError>> = source.stream.collect().await;
    // Usage is swallowed before the fan-out merge; the translator still emits its
    // Status flush + final Artifact for the text, so NO Usage event may survive.
    assert!(
        out.iter()
            .all(|r| r.as_ref().map_or(true, |e| e.kind() != &EventKind::Usage)),
        "no Usage event may survive the fan-out source",
    );
    let artifact = out
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .find(|e| e.kind() == &EventKind::Artifact)
        .expect("artifact present");
    assert_eq!(artifact.text(), "ok");
}

#[tokio::test]
async fn fanout_streaming_merges_both_sources_with_terminal() {
    // FakeBackend yields Text("KIRO") + Done -> kiro artifact "KIRO".
    // FakeDelegation yields status("work") + artifact("PEER") -> peer artifact.
    // Both sources labeled; terminal frame is Completed.
    let deleg = FakeDelegation::new(
        vec![Ok(Event::status("work")), Ok(Event::artifact("PEER"))],
        Some("p1"),
    );
    let srv = build_fanout(FakeBackend::new(), Arc::new(FakeStore::default()), deleg);

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            fanout_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let payloads = sse_data_payloads(&body);
    assert!(
        !payloads.is_empty(),
        "fan-out SSE must emit at least one frame: {body}"
    );

    // Parse all payloads as StreamResponse (wire conformance).
    let parsed: Vec<a2a::StreamResponse> = payloads
        .iter()
        .map(|p| {
            serde_json::from_str(p)
                .unwrap_or_else(|e| panic!("payload must parse as StreamResponse: {e}: {p}"))
        })
        .collect();

    // There must be an artifact from kiro source.
    let has_kiro_artifact = parsed.iter().any(|sr| {
        matches!(sr, a2a::StreamResponse::ArtifactUpdate(e)
            if e.metadata.as_ref()
                .and_then(|m| m.get("a2a-bridge.source"))
                .and_then(|v| v.as_str())
                == Some("kiro")
        )
    });
    assert!(
        has_kiro_artifact,
        "fan-out SSE must contain a kiro-labeled artifact: {body}"
    );

    // There must be an artifact from peer source.
    let has_peer_artifact = parsed.iter().any(|sr| {
        matches!(sr, a2a::StreamResponse::ArtifactUpdate(e)
            if e.metadata.as_ref()
                .and_then(|m| m.get("a2a-bridge.source"))
                .and_then(|v| v.as_str())
                == Some("peer")
        )
    });
    assert!(
        has_peer_artifact,
        "fan-out SSE must contain a peer-labeled artifact: {body}"
    );

    // The LAST frame must be a terminal statusUpdate(Completed).
    let last = parsed.last().unwrap();
    assert!(
        matches!(
            last,
            a2a::StreamResponse::StatusUpdate(e)
                if e.status.state == a2a::TaskState::Completed
        ),
        "final fan-out frame must be terminal statusUpdate(Completed): {:?}",
        payloads.last()
    );
}

#[tokio::test]
async fn fanout_local_source_labeled_from_config() {
    // The local-source label is fed from `[agent] name`, not hardcoded "kiro".
    // With a "codex" agent the fan-out local artifact must be labeled "codex".
    let deleg = FakeDelegation::new(
        vec![Ok(Event::status("work")), Ok(Event::artifact("PEER"))],
        Some("p1"),
    );
    let srv = build_fanout_labeled(
        FakeBackend::new(),
        Arc::new(FakeStore::default()),
        deleg,
        "codex",
    );

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            fanout_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let payloads = sse_data_payloads(&body);
    let parsed: Vec<a2a::StreamResponse> = payloads
        .iter()
        .map(|p| serde_json::from_str(p).expect("payload parses as StreamResponse"))
        .collect();

    // The local source's artifact must be labeled "codex" (wire-observable),
    // and NOT "kiro".
    let has_codex_artifact = parsed.iter().any(|sr| {
        matches!(sr, a2a::StreamResponse::ArtifactUpdate(e)
            if e.metadata.as_ref()
                .and_then(|m| m.get("a2a-bridge.source"))
                .and_then(|v| v.as_str())
                == Some("codex")
        )
    });
    assert!(
        has_codex_artifact,
        "fan-out local source must be labeled 'codex' (from agent.name): {body}"
    );
    let has_kiro_artifact = parsed.iter().any(|sr| {
        matches!(sr, a2a::StreamResponse::ArtifactUpdate(e)
            if e.metadata.as_ref()
                .and_then(|m| m.get("a2a-bridge.source"))
                .and_then(|v| v.as_str())
                == Some("kiro")
        )
    });
    assert!(
        !has_kiro_artifact,
        "no source should be hardcoded 'kiro' when agent.name is 'codex': {body}"
    );
}

// ---- Task 6: fan-out cancel-all (immediate Kiro, latched peer, per-source guard) ----

/// Backend that counts `cancel(session)` calls and exposes a never-ending
/// prompt stream (so the kiro source stays ALIVE until cancelled). Used to
/// assert exactly-one Kiro cancel and immediate (non-peer-blocked) cancel.
struct CountingIdleBackend {
    cancel_count: Arc<std::sync::atomic::AtomicUsize>,
}
impl CountingIdleBackend {
    fn new() -> (Arc<Self>, Arc<std::sync::atomic::AtomicUsize>) {
        let cancel_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Arc::new(Self {
                cancel_count: cancel_count.clone(),
            }),
            cancel_count,
        )
    }
}
#[async_trait::async_trait]
impl AgentBackend for CountingIdleBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        // One Text frame, then hang forever — an IDLE kiro stream.
        let s = async_stream::stream! {
            yield Ok(Update::Text("KWORK".into()));
            futures::future::pending::<()>().await;
        };
        Ok(Box::pin(s))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        self.cancel_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Backend whose prompt ends immediately (kiro source FINISHES) and which
/// counts cancels — used to prove a finished source is a cancel no-op.
struct CountingDoneBackend {
    cancel_count: Arc<std::sync::atomic::AtomicUsize>,
}
impl CountingDoneBackend {
    fn new() -> (Arc<Self>, Arc<std::sync::atomic::AtomicUsize>) {
        let cancel_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Arc::new(Self {
                cancel_count: cancel_count.clone(),
            }),
            cancel_count,
        )
    }
}
#[async_trait::async_trait]
impl AgentBackend for CountingDoneBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let updates = vec![
            Ok(Update::Text("KDONE".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ];
        Ok(Box::pin(tokio_stream::iter(updates)))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        self.cancel_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn fanout_cancel_cancels_all_sources_exactly_once() {
    // A fan-out streaming task with both sources ALIVE (kiro idle, peer idle).
    // POST an inbound CancelTask -> backend.cancel recorded exactly once AND
    // delegation.cancel recorded exactly once; terminal is Canceled.
    let (backend, kiro_cancels) = CountingIdleBackend::new();
    let deleg = FakeDelegation::idle(vec![Ok(Event::status("pwork"))], Some("p1"));
    let peer_cancels = deleg.cancels();
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_fanout(backend, store.clone(), deleg);

    // Open the fan-out stream; keep the response so the supervisor stays alive.
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            fanout_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Wait until the task is marked fan-out (producer started).
    let local = TaskId::parse("task-1").unwrap();
    wait_until(|| futures::executor::block_on(store.is_fanout(&local)).unwrap_or(false)).await;

    // POST CancelTask.
    let resp2 = router(srv)
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "task-1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);

    // Both sources cancelled, each exactly once.
    wait_until(|| {
        kiro_cancels.load(Ordering::SeqCst) >= 1
            && peer_cancels.lock().unwrap().iter().any(|c| c == "p1")
    })
    .await;
    // Give any duplicate-cancel race time to (incorrectly) fire.
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        kiro_cancels.load(Ordering::SeqCst),
        1,
        "backend.cancel must fire exactly once"
    );
    let peers: Vec<String> = peer_cancels.lock().unwrap().clone();
    assert_eq!(
        peers,
        vec!["p1".to_string()],
        "delegation.cancel must fire exactly once for the peer"
    );

    // Terminal frame on the stream is Canceled.
    let body = body_string(resp).await;
    let payloads = sse_data_payloads(&body);
    let last = payloads.last().expect("at least one SSE frame");
    let sr: a2a::StreamResponse = serde_json::from_str(last)
        .unwrap_or_else(|e| panic!("final frame must parse as StreamResponse: {e}: {last}"));
    assert!(
        matches!(
            &sr,
            a2a::StreamResponse::StatusUpdate(e)
                if e.status.state == a2a::TaskState::Canceled
        ),
        "final fan-out frame must be terminal statusUpdate(Canceled): {last}"
    );
}

#[tokio::test]
async fn fanout_cancel_does_not_block_on_peer_id() {
    // Peer id is NOT yet known at cancel time (late_peer: appears after first
    // event). Kiro cancel must fire IMMEDIATELY (within a short bound) without
    // waiting on the peer id; the peer cancel is latched and applied once the
    // watch yields an id.
    let (backend, kiro_cancels) = CountingIdleBackend::new();
    // Peer is idle (still running) and its id binds late. The Kiro cancel must
    // not wait on the peer id; the peer cancel is latched and applied once the
    // watch yields the id.
    let deleg = FakeDelegation::idle_late_peer(vec![Ok(Event::status("pwork"))], "p1");
    let peer_cancels = deleg.cancels();
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_fanout(backend, store.clone(), deleg);

    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            fanout_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let local = TaskId::parse("task-1").unwrap();
    wait_until(|| futures::executor::block_on(store.is_fanout(&local)).unwrap_or(false)).await;

    // POST CancelTask and assert Kiro cancel fired within a short bound,
    // regardless of the peer id.
    let resp2 = router(srv)
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "task-1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);

    // Immediate Kiro cancel: within ~300ms (does not await the peer id).
    let mut kiro_fired = false;
    for _ in 0..30 {
        if kiro_cancels.load(Ordering::SeqCst) >= 1 {
            kiro_fired = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        kiro_fired,
        "Kiro cancel must fire immediately, not blocked on the peer id"
    );

    // The peer cancel is latched and applied once the id appears.
    wait_until(|| peer_cancels.lock().unwrap().iter().any(|c| c == "p1")).await;
    let _ = body_string(resp).await;
}

#[tokio::test]
async fn fanout_caller_disconnect_cancels_all() {
    // Drop the SSE receiver mid-stream -> both backend.cancel and
    // delegation.cancel recorded.
    let (backend, kiro_cancels) = CountingIdleBackend::new();
    let deleg = FakeDelegation::idle(vec![Ok(Event::status("pwork"))], Some("p1"));
    let peer_cancels = deleg.cancels();
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_fanout(backend, store.clone(), deleg);

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            fanout_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let local = TaskId::parse("task-1").unwrap();
    wait_until(|| futures::executor::block_on(store.is_fanout(&local)).unwrap_or(false)).await;

    // Drop the response (and its SSE receiver) -> caller disconnect.
    drop(resp);

    wait_until(|| {
        kiro_cancels.load(Ordering::SeqCst) >= 1
            && peer_cancels.lock().unwrap().iter().any(|c| c == "p1")
    })
    .await;
    assert_eq!(
        kiro_cancels.load(Ordering::SeqCst),
        1,
        "disconnect must cancel the kiro source exactly once: {}",
        kiro_cancels.load(Ordering::SeqCst)
    );
    assert!(
        peer_cancels.lock().unwrap().iter().any(|c| c == "p1"),
        "disconnect must cancel the peer source: {:?}",
        peer_cancels.lock().unwrap()
    );
}

#[tokio::test]
async fn fanout_cancel_after_one_source_finished_cancels_only_survivor() {
    // Kiro finishes (its stream ends); peer stays idle. Cancel ->
    // delegation.cancel(peer) fires; backend.cancel is NOT called for the
    // already-finished kiro.
    let (backend, kiro_cancels) = CountingDoneBackend::new();
    let deleg = FakeDelegation::idle(vec![Ok(Event::status("pwork"))], Some("p1"));
    let peer_cancels = deleg.cancels();
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_fanout(backend, store.clone(), deleg);

    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            fanout_params(),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let local = TaskId::parse("task-1").unwrap();
    wait_until(|| futures::executor::block_on(store.is_fanout(&local)).unwrap_or(false)).await;

    // Give the kiro source time to finish (its stream ends quickly).
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    // POST CancelTask.
    let resp2 = router(srv)
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "task-1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);

    // Peer (the survivor) is cancelled.
    wait_until(|| peer_cancels.lock().unwrap().iter().any(|c| c == "p1")).await;
    // The finished kiro source is a cancel no-op.
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        kiro_cancels.load(Ordering::SeqCst),
        0,
        "a finished kiro source must NOT be cancelled"
    );
    assert!(
        peer_cancels.lock().unwrap().iter().any(|c| c == "p1"),
        "the surviving peer source must be cancelled"
    );
    let _ = body_string(resp).await;
}

#[tokio::test]
async fn cancel_task_fanout_cancels_both() {
    // cancel_task() must branch on is_fanout: for a fan-out task, cancel BOTH
    // the Kiro session (backend.cancel) AND the peer (delegation.cancel),
    // each exactly once. We pre-seed the store as a fan-out task with both a
    // session and a peer mapping, so cancel_task() exercises the both-branch
    // directly (no live stream needed).
    let (backend, kiro_cancels) = CountingDoneBackend::new();
    let deleg = FakeDelegation::new(vec![Ok(Event::artifact("DONE"))], Some("p1"));
    let peer_cancels = deleg.cancels();
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_fanout(backend, store.clone(), deleg);

    let local = TaskId::parse("task-1").unwrap();
    let session = SessionId::parse("session-task-1").unwrap();
    store.put(&local, &session).await.unwrap();
    store
        .set_peer_task(&local, &PeerTaskId("p1".into()))
        .await
        .unwrap();
    store.set_fanout(&local).await.unwrap();

    let resp = router(srv)
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "task-1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    wait_until(|| {
        kiro_cancels.load(Ordering::SeqCst) >= 1
            && peer_cancels.lock().unwrap().iter().any(|c| c == "p1")
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert_eq!(
        kiro_cancels.load(Ordering::SeqCst),
        1,
        "fan-out cancel_task must cancel the Kiro session exactly once"
    );
    assert_eq!(
        peer_cancels.lock().unwrap().clone(),
        vec!["p1".to_string()],
        "fan-out cancel_task must cancel the peer exactly once"
    );
}

/// Backend whose `cancel` ALWAYS errors — used to prove the fan-out
/// `cancel_task()` path does not orphan the peer when the Kiro cancel fails.
struct CancelErrBackend;
#[async_trait::async_trait]
impl AgentBackend for CancelErrBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        Ok(Box::pin(tokio_stream::iter(vec![Ok(Update::Done {
            stop_reason: "end_turn".into(),
            prefix_attestation: Default::default(),
        })])))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Err(BridgeError::agent_crashed("test: cancel always errors"))
    }
}

#[tokio::test]
async fn cancel_task_fanout_kiro_cancel_error_still_cancels_peer() {
    // Robustness: in the fan-out cancel_task() path, if the Kiro
    // `backend.cancel` returns Err, the peer cancel MUST still fire (no
    // orphaned upstream task) and the handler must still return a sensible
    // result rather than bailing before the peer-cancel block.
    let backend: Arc<dyn AgentBackend> = Arc::new(CancelErrBackend);
    let deleg = FakeDelegation::new(vec![Ok(Event::artifact("DONE"))], Some("p1"));
    let peer_cancels = deleg.cancels();
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_fanout(backend, store.clone(), deleg);

    let local = TaskId::parse("task-1").unwrap();
    let session = SessionId::parse("session-task-1").unwrap();
    store.put(&local, &session).await.unwrap();
    store
        .set_peer_task(&local, &PeerTaskId("p1".into()))
        .await
        .unwrap();
    store.set_fanout(&local).await.unwrap();

    let resp = router(srv)
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "task-1" }),
            "1.0",
        ))
        .await
        .unwrap();
    // Handler still returns a sensible (HTTP 200) JSON-RPC response.
    assert_eq!(resp.status(), StatusCode::OK);

    wait_until(|| peer_cancels.lock().unwrap().iter().any(|c| c == "p1")).await;
    assert_eq!(
        peer_cancels.lock().unwrap().clone(),
        vec!["p1".to_string()],
        "the peer must NOT be orphaned when the Kiro cancel errors"
    );
}

// ---- Task 10: registry-resolved local dispatch + per-session config ----

/// A backend that records the `EffectiveConfig` it received via
/// `configure_session` and reports a unique tag (its `id`) when prompted, so a
/// test can prove WHICH agent's backend was driven. Yields Text(id) + Done.
struct RecordingBackend {
    id: String,
    prompted: AtomicBool,
    /// Records the full `SessionSpec` from the most recent `configure_session` call,
    /// so tests can assert both `spec.config` (model/effort/mode) and `spec.cwd`.
    configured: Arc<Mutex<Option<SessionSpec>>>,
}
impl RecordingBackend {
    fn new(id: &str) -> (Arc<Self>, Arc<Mutex<Option<SessionSpec>>>) {
        let configured = Arc::new(Mutex::new(None));
        (
            Arc::new(Self {
                id: id.to_owned(),
                prompted: AtomicBool::new(false),
                configured: configured.clone(),
            }),
            configured,
        )
    }
}
#[async_trait::async_trait]
impl AgentBackend for RecordingBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        self.prompted.store(true, Ordering::SeqCst);
        let updates = vec![
            Ok(Update::Text(self.id.clone())),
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
        _session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<(), BridgeError> {
        *self.configured.lock().unwrap() = Some(spec.clone());
        Ok(())
    }
}

/// A lease that decrements a shared counter on drop — so a test can assert the
/// slot's active-task count returns to zero after the binding is evicted.
struct CountingLease {
    count: Arc<std::sync::atomic::AtomicUsize>,
}
impl Drop for CountingLease {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
    }
}
impl Lease for CountingLease {}

/// A registry over `RecordingBackend`s that tracks a per-agent live-lease count:
/// `resolve` increments the agent's counter (handing out a `CountingLease` that
/// decrements on drop) so a test can assert eviction released the lease, and
/// `apply` can REMOVE an agent so a follow-up that re-resolved it would fail —
/// proving the follow-up uses the BOUND Arc instead. `resolve_calls` counts how
/// many times `resolve` has been called per agent (monotonic, never decremented)
/// so warm-reuse tests can prove a backend is never re-resolved/re-spawned.
struct CountingRegistry {
    default: AgentId,
    inner: tokio::sync::Mutex<CountingRegistryInner>,
    leases: std::collections::HashMap<String, Arc<std::sync::atomic::AtomicUsize>>,
    /// Monotonically-increasing count of `resolve()` calls per agent key.
    resolve_calls: std::collections::HashMap<String, Arc<std::sync::atomic::AtomicUsize>>,
    /// Counts how many times a NEW backend instance was "spawned" for an agent.
    /// In this test registry the backend is pre-built, so `spawn_counts` increments
    /// only on the very first `resolve()` call for each agent and stays at 1 for all
    /// subsequent calls (modelling warm-process reuse). A real CWD-keyed-spawn
    /// regression would require a new backend per CWD → this counter would reach 2.
    spawn_counts: std::collections::HashMap<String, Arc<std::sync::atomic::AtomicUsize>>,
}
struct CountingRegistryInner {
    entries: std::collections::HashMap<String, AgentEntry>,
    backends: std::collections::HashMap<String, Arc<dyn AgentBackend>>,
}
impl CountingRegistry {
    fn new(default: &str, agents: Vec<(AgentEntry, Arc<dyn AgentBackend>)>) -> Arc<Self> {
        let mut entries = std::collections::HashMap::new();
        let mut backends = std::collections::HashMap::new();
        let mut leases = std::collections::HashMap::new();
        let mut resolve_calls = std::collections::HashMap::new();
        let mut spawn_counts = std::collections::HashMap::new();
        for (entry, backend) in agents {
            let key = entry.id.as_str().to_owned();
            leases.insert(
                key.clone(),
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            );
            resolve_calls.insert(
                key.clone(),
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            );
            spawn_counts.insert(
                key.clone(),
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            );
            entries.insert(key.clone(), entry);
            backends.insert(key, backend);
        }
        Arc::new(Self {
            default: AgentId::parse(default).unwrap(),
            inner: tokio::sync::Mutex::new(CountingRegistryInner { entries, backends }),
            leases,
            resolve_calls,
            spawn_counts,
        })
    }
    /// The current live-lease count for an agent (0 once all its leases dropped).
    fn lease_count(&self, id: &str) -> usize {
        self.leases
            .get(id)
            .map(|c| c.load(Ordering::SeqCst))
            .unwrap_or(0)
    }
    /// Total number of `resolve()` calls ever made for `id` (monotonic — never
    /// decrements). Use this to prove a backend is NOT re-resolved across requests.
    fn resolve_call_count(&self, id: &str) -> usize {
        self.resolve_calls
            .get(id)
            .map(|c| c.load(Ordering::SeqCst))
            .unwrap_or(0)
    }
    /// How many times the backend for `id` was "spawned" (i.e. first activated).
    /// Stays at 1 across all warm-reuse resolves. Guards against CWD-keyed-spawn
    /// regressions: if per-request cwd were threaded into the spawn key, a second
    /// distinct cwd would produce a second backend → this count would reach 2.
    fn spawn_count(&self, id: &str) -> usize {
        self.spawn_counts
            .get(id)
            .map(|c| c.load(Ordering::SeqCst))
            .unwrap_or(0)
    }
}
#[async_trait::async_trait]
impl AgentRegistry for CountingRegistry {
    async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
        let key = id.as_str();
        let inner = self.inner.lock().await;
        match (inner.entries.get(key), inner.backends.get(key)) {
            (Some(entry), Some(backend)) => {
                let count = self.leases.get(key).expect("agent has a lease counter");
                count.fetch_add(1, Ordering::SeqCst);
                if let Some(rc) = self.resolve_calls.get(key) {
                    // Increment spawn_counts only on the first ever resolve (the
                    // backend "comes alive" once; subsequent resolves are warm reuse).
                    let prev = rc.fetch_add(1, Ordering::SeqCst);
                    if prev == 0 {
                        if let Some(sc) = self.spawn_counts.get(key) {
                            sc.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
                Ok(Resolved {
                    entry: Arc::new(entry.clone()),
                    backend: backend.clone(),
                    lease: Box::new(CountingLease {
                        count: count.clone(),
                    }),
                })
            }
            _ => Err(BridgeError::UnknownAgent { id: key.to_owned() }),
        }
    }
    fn default_id(&self) -> AgentId {
        self.default.clone()
    }
    async fn apply(&self, _snap: RegistrySnapshot) -> Result<(), BridgeError> {
        Ok(())
    }
    fn list(&self) -> Vec<AgentId> {
        Vec::new()
    }
}
impl CountingRegistry {
    /// Test-only mutation standing in for an `apply` that REMOVES `id` (the real
    /// reconcile drains on the lease; here we just make a future `resolve(id)` fail).
    async fn remove_agent(&self, id: &str) {
        let mut inner = self.inner.lock().await;
        inner.entries.remove(id);
        inner.backends.remove(id);
    }
}

/// A `RecordingBackend`-like backend that additionally records `cancel` and
/// `forget_session` calls, so a test can prove cancel reached the BOUND backend
/// and that eviction forgot the per-session stash.
struct TrackingBackend {
    id: String,
    cancelled: AtomicBool,
    forgotten: AtomicBool,
    /// Set the first time `prompt` is called — lets a test prove which backend
    /// instance a (follow-up) dispatch actually reached.
    prompted: AtomicBool,
    /// When true, `prompt` hangs forever after one Text frame (an idle stream
    /// keeping the producer — and thus the binding — alive for follow-up tests).
    idle: bool,
}
impl TrackingBackend {
    fn new(id: &str, idle: bool) -> Arc<Self> {
        Arc::new(Self {
            id: id.to_owned(),
            cancelled: AtomicBool::new(false),
            forgotten: AtomicBool::new(false),
            prompted: AtomicBool::new(false),
            idle,
        })
    }
    fn was_prompted(&self) -> bool {
        self.prompted.load(Ordering::SeqCst)
    }
    /// Clear the prompt flag so a later dispatch can be attributed in isolation.
    fn clear_prompted(&self) {
        self.prompted.store(false, Ordering::SeqCst);
    }
}
#[async_trait::async_trait]
impl AgentBackend for TrackingBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        self.prompted.store(true, Ordering::SeqCst);
        let id = self.id.clone();
        if self.idle {
            let s = async_stream::stream! {
                yield Ok(Update::Text(id));
                futures::future::pending::<()>().await;
            };
            Ok(Box::pin(s))
        } else {
            let updates = vec![
                Ok(Update::Text(id)),
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ];
            Ok(Box::pin(tokio_stream::iter(updates)))
        }
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        self.cancelled.store(true, Ordering::SeqCst);
        Ok(())
    }
    async fn forget_session(&self, _session: &SessionId) {
        self.forgotten.store(true, Ordering::SeqCst);
    }
}

type ConfiguredSessions = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct WarmRecordingBackend {
    sessions: Arc<Mutex<Vec<String>>>,
    forgotten: Arc<Mutex<Vec<String>>>,
    cancels: Arc<Mutex<Vec<String>>>,
    configured: ConfiguredSessions,
    configure_gate: Mutex<Option<oneshot::Receiver<()>>>,
    configure_entered: tokio::sync::Notify,
    stream_gate: Mutex<Option<oneshot::Receiver<()>>>,
    forget_gate: Mutex<Option<oneshot::Receiver<()>>>,
    forget_entered: tokio::sync::Notify,
    prompted_parts: Arc<Mutex<Vec<Vec<String>>>>,
    release_gate: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    release_started: Arc<tokio::sync::Notify>,
    release_finished: tokio::sync::Notify,
    release_started_count: AtomicUsize,
    diagnostics: Mutex<Vec<Arc<dyn DiagnosticObserver>>>,
}

impl WarmRecordingBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sessions: Arc::new(Mutex::new(Vec::new())),
            forgotten: Arc::new(Mutex::new(Vec::new())),
            cancels: Arc::new(Mutex::new(Vec::new())),
            configured: Arc::new(Mutex::new(Vec::new())),
            configure_gate: Mutex::new(None),
            configure_entered: tokio::sync::Notify::new(),
            stream_gate: Mutex::new(None),
            forget_gate: Mutex::new(None),
            forget_entered: tokio::sync::Notify::new(),
            prompted_parts: Arc::new(Mutex::new(Vec::new())),
            release_gate: Arc::new(Mutex::new(None)),
            release_started: Arc::new(tokio::sync::Notify::new()),
            release_finished: tokio::sync::Notify::new(),
            release_started_count: AtomicUsize::new(0),
            diagnostics: Mutex::new(Vec::new()),
        })
    }

    fn prompted_parts(&self) -> Vec<Vec<String>> {
        self.prompted_parts.lock().unwrap().clone()
    }

    fn clear_prompted_parts(&self) {
        self.prompted_parts.lock().unwrap().clear();
    }

    fn configured(&self) -> Vec<(String, Option<String>)> {
        self.configured.lock().unwrap().clone()
    }

    fn cancels(&self) -> Vec<String> {
        self.cancels.lock().unwrap().clone()
    }

    fn forgotten(&self) -> Vec<String> {
        self.forgotten.lock().unwrap().clone()
    }

    fn diagnostics(&self) -> Vec<Arc<dyn DiagnosticObserver>> {
        self.diagnostics.lock().unwrap().clone()
    }

    fn gate_release_session(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.release_gate.lock().unwrap() = Some(rx);
        tx
    }

    async fn wait_release_started(&self) {
        for _ in 0..50 {
            if self.release_started_count.load(Ordering::SeqCst) > 0 {
                return;
            }
            let notified = self.release_started.notified();
            if self.release_started_count.load(Ordering::SeqCst) > 0 {
                return;
            }
            let _ = tokio::time::timeout(std::time::Duration::from_millis(10), notified).await;
        }
        panic!("release_session did not start");
    }
}

#[async_trait::async_trait]
impl AgentBackend for WarmRecordingBackend {
    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        Ok(BackendResourceFlightV1::LegacyV2)
    }

    async fn prompt(&self, s: &SessionId, p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        self.prompted_parts
            .lock()
            .unwrap()
            .push(p.iter().map(|x| x.text.clone()).collect());
        self.sessions.lock().unwrap().push(s.as_str().to_owned());
        let updates = vec![
            Ok(Update::Usage(UsageSnapshot {
                used: Some(14584),
                size: Some(258400),
                cost: None,
                terminal: None,
                at_ms: 0,
            })),
            Ok(Update::Text("warm".into())),
            Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ];
        let gate = self.stream_gate.lock().unwrap().take();
        Ok(Box::pin(async_stream::stream! {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            for update in updates {
                yield update;
            }
        }))
    }

    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        assert!(observers.rich.is_none());
        self.diagnostics.lock().unwrap().push(observers.diagnostic);
        self.prompt(session, parts).await
    }

    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        self.cancels.lock().unwrap().push(_s.as_str().to_owned());
        Ok(())
    }

    async fn configure_session(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<(), BridgeError> {
        self.configured.lock().unwrap().push((
            session.as_str().to_owned(),
            spec.cwd.as_ref().map(|cwd| cwd.as_str().to_owned()),
        ));
        let gate = self.configure_gate.lock().unwrap().take();
        self.configure_entered.notify_one();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(())
    }

    async fn forget_session(&self, session: &SessionId) {
        let gate = self.forget_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            self.forget_entered.notify_one();
            let _ = gate.await;
        }
        self.forgotten
            .lock()
            .unwrap()
            .push(session.as_str().to_owned());
    }

    async fn release_session(&self, session: &SessionId) {
        self.forgotten
            .lock()
            .unwrap()
            .push(session.as_str().to_owned());
        let gate = self.release_gate.lock().unwrap().take();
        self.release_started_count.fetch_add(1, Ordering::SeqCst);
        self.release_started.notify_waiters();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        self.release_finished.notify_one();
    }
}

struct WarmErrorBackend {
    error: BridgeError,
    prompt_open: bool,
    releases: AtomicUsize,
    release_gate: Mutex<Option<oneshot::Receiver<()>>>,
    release_completed: tokio::sync::Notify,
    cancels: AtomicUsize,
    cancel_completed: tokio::sync::Notify,
}

impl WarmErrorBackend {
    async fn wait_for_release_or_cancel(&self) -> &'static str {
        loop {
            let release = self.release_completed.notified();
            let cancel = self.cancel_completed.notified();
            if self.releases.load(Ordering::SeqCst) > 0 {
                return "release";
            }
            if self.cancels.load(Ordering::SeqCst) > 0 {
                return "cancel";
            }
            tokio::select! {
                _ = release => {}
                _ = cancel => {}
            }
        }
    }
}

#[async_trait::async_trait]
impl AgentBackend for WarmErrorBackend {
    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        Ok(BackendResourceFlightV1::LegacyV2)
    }

    async fn prompt(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        if self.prompt_open {
            return Err(self.error.clone());
        }
        Ok(Box::pin(tokio_stream::iter(vec![Err(self.error.clone())])))
    }

    async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        self.cancel_completed.notify_waiters();
        Ok(())
    }

    async fn configure_session(
        &self,
        _session: &SessionId,
        _spec: &SessionSpec,
    ) -> Result<(), BridgeError> {
        Ok(())
    }

    async fn release_session_checked(
        &self,
        _session: &SessionId,
    ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        let gate = self.release_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        self.release_completed.notify_waiters();
        Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete)
    }
}

fn warm_structured_failure(class: DiagnosticFailureClass) -> BridgeError {
    BridgeError::agent_failure(
        FailureDiagnostic::build_static_code(
            FailureDiagnosticInput {
                failed_phase: DiagnosticPhase::PromptStream,
                last_completed_phase: Some(DiagnosticPhase::PromptStart),
                class,
                disposition: FailureDisposition::Fatal,
                code: "ignored".to_owned(),
                summary: "bounded test failure".to_owned(),
                causes: vec!["deepest sanitized cause".to_owned()],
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

// Build the warm-session test server (mirrors session_clear_dispatch :6510-6536).
fn seed_test_server() -> (
    Arc<InboundServer>,
    Arc<crate::session_manager::SessionManager>,
    Arc<WarmRecordingBackend>,
) {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let coord = test_coordinator(
        registry as Arc<dyn AgentRegistry>,
        store,
        Arc::new(AutoApprove),
    );
    let sm = coord.session_manager.clone();
    let srv = Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    (srv, sm, backend)
}

fn warm_error_server(
    error: BridgeError,
) -> (
    Arc<InboundServer>,
    Arc<crate::session_manager::SessionManager>,
    Arc<WarmErrorBackend>,
) {
    let backend = Arc::new(WarmErrorBackend {
        error,
        prompt_open: false,
        releases: AtomicUsize::new(0),
        release_gate: Mutex::new(None),
        release_completed: tokio::sync::Notify::new(),
        cancels: AtomicUsize::new(0),
        cancel_completed: tokio::sync::Notify::new(),
    });
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let coord = test_coordinator(
        registry as Arc<dyn AgentRegistry>,
        store,
        Arc::new(AutoApprove),
    );
    let sm = coord.session_manager.clone();
    let srv = Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    (srv, sm, backend)
}

async fn wait_idle(sm: &crate::session_manager::SessionManager, ctx: &ContextId) {
    for _ in 0..50 {
        if matches!(sm.status(ctx).await.as_ref().map(|s| s.state), Some("idle")) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("session did not reach idle");
}

#[tokio::test]
async fn warm_workflow_dispatch_checks_out_child() {
    use bridge_workflow::executor::{NodeTurnExit, WorkflowNodeDispatcher, WorkflowRunContext};
    use bridge_workflow::graph::WorkflowNode;

    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry as Arc<dyn AgentRegistry>,
        std::time::Duration::from_secs(60),
    ));
    let parent = ContextId::parse("parent").unwrap();
    let child = ContextId::parse("parent::workflow::wf::node::n1").unwrap();
    let cwd = SessionCwd::parse("/tmp/a2a-warm-workflow").unwrap();
    let dispatcher = WarmWorkflowNodeDispatcher {
        sm: sm.clone(),
        parent: parent.clone(),
        cwd: Some(cwd.clone()),
    };
    let node = WorkflowNode {
        model: None,
        effort: None,
        mode: None,
        id: bridge_core::ids::NodeId::parse("n1").unwrap(),
        agent: AgentId::parse("a").unwrap(),
        prompt_template: "go".into(),
        inputs: vec![],
        retry: None,
        harvest_sanitization: None,
    };
    let ctx = WorkflowRunContext {
        session_cwd: Some(cwd.clone()),
        make_rich_sink: None,
        ..WorkflowRunContext::default()
    };

    let turn = dispatcher
        .checkout("wf", &node, "run-1", &ctx)
        .await
        .expect("checkout child");
    assert_eq!(turn.seed, None);
    assert_eq!(
        turn.session.as_str(),
        "ctx-parent::workflow::wf::node::n1-g0"
    );
    assert_eq!(
        sm.status(&child).await.as_ref().map(|s| s.state),
        Some("running")
    );
    assert_eq!(
        backend.configured(),
        vec![(
            "ctx-parent::workflow::wf::node::n1-g0".to_string(),
            Some(cwd.as_str().to_string())
        )]
    );

    turn.cleanup.on_exit(NodeTurnExit::Normal).await;
    assert_eq!(
        sm.status(&child).await.as_ref().map(|s| s.state),
        Some("idle")
    );
    assert!(
        backend.forgotten().is_empty(),
        "normal exit must finish_turn, not release"
    );

    let turn = dispatcher
        .checkout("wf", &node, "run-2", &WorkflowRunContext::default())
        .await
        .expect("checkout child after normal finish");
    turn.cleanup.on_exit(NodeTurnExit::Canceled).await;
    assert_eq!(
        sm.status(&child).await.as_ref().map(|s| s.state),
        Some("idle")
    );
    assert_eq!(
        backend.cancels(),
        vec!["ctx-parent::workflow::wf::node::n1-g0".to_string()]
    );

    let turn = dispatcher
        .checkout("wf", &node, "run-3", &WorkflowRunContext::default())
        .await
        .expect("checkout child after cancel");
    turn.cleanup
        .on_exit(NodeTurnExit::Error(BridgeError::AgentCrashed {
            reason: "backend died".into(),
        }))
        .await;
    assert!(
        sm.status(&child).await.is_none(),
        "agent crash must expire/release the child"
    );
    assert_eq!(
        backend.forgotten(),
        vec!["ctx-parent::workflow::wf::node::n1-g0".to_string()]
    );

    let turn = dispatcher
        .checkout("wf", &node, "run-4", &WorkflowRunContext::default())
        .await
        .expect("checkout child after expire");
    turn.cleanup
        .on_exit(NodeTurnExit::Error(BridgeError::FrameError))
        .await;
    assert_eq!(
        sm.status(&child).await.as_ref().map(|s| s.state),
        Some("idle")
    );
    assert_eq!(
        backend.forgotten(),
        vec!["ctx-parent::workflow::wf::node::n1-g0".to_string()]
    );
}

#[tokio::test]
async fn warm_workflow_cleanup_expires_structured_failures_and_preserves_legacy_branches() {
    use bridge_workflow::executor::{NodeTurnExit, WorkflowNodeDispatcher, WorkflowRunContext};
    use bridge_workflow::graph::WorkflowNode;

    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry as Arc<dyn AgentRegistry>,
        std::time::Duration::from_secs(60),
    ));
    let dispatcher = WarmWorkflowNodeDispatcher {
        sm: sm.clone(),
        parent: ContextId::parse("parent-structured").unwrap(),
        cwd: None,
    };
    let node = WorkflowNode {
        model: None,
        effort: None,
        mode: None,
        id: bridge_core::ids::NodeId::parse("n1").unwrap(),
        agent: AgentId::parse("a").unwrap(),
        prompt_template: "go".into(),
        inputs: vec![],
        retry: None,
        harvest_sanitization: None,
    };

    for (index, class) in [
        DiagnosticFailureClass::Transport,
        DiagnosticFailureClass::AgentProcess,
        DiagnosticFailureClass::Timeout,
    ]
    .into_iter()
    .enumerate()
    {
        let workflow = format!("wf-{index}");
        let child =
            ContextId::parse(format!("parent-structured::workflow::{workflow}::node::n1")).unwrap();
        let turn = dispatcher
            .checkout_observed(
                &workflow,
                &node,
                "run",
                &WorkflowRunContext::default(),
                direct_diagnostic_observer(),
            )
            .await
            .unwrap();
        turn.cleanup
            .on_exit(NodeTurnExit::Error(warm_structured_failure(class)))
            .await;
        assert!(sm.status(&child).await.is_none(), "{class:?}");
    }

    let legacy_finish_child =
        ContextId::parse("parent-structured::workflow::wf-legacy-finish::node::n1").unwrap();
    let turn = dispatcher
        .checkout_observed(
            "wf-legacy-finish",
            &node,
            "run",
            &WorkflowRunContext::default(),
            direct_diagnostic_observer(),
        )
        .await
        .unwrap();
    turn.cleanup
        .on_exit(NodeTurnExit::Error(BridgeError::StoreFailure))
        .await;
    assert_eq!(sm.status(&legacy_finish_child).await.unwrap().state, "idle");

    let legacy_crash_child =
        ContextId::parse("parent-structured::workflow::wf-legacy-crash::node::n1").unwrap();
    let turn = dispatcher
        .checkout_observed(
            "wf-legacy-crash",
            &node,
            "run",
            &WorkflowRunContext::default(),
            direct_diagnostic_observer(),
        )
        .await
        .unwrap();
    turn.cleanup
        .on_exit(NodeTurnExit::Error(BridgeError::agent_crashed("legacy")))
        .await;
    assert!(sm.status(&legacy_crash_child).await.is_none());
}

#[tokio::test]
async fn warm_workflow_arms_structured_expiry_before_rich_sink_flush() {
    use bridge_workflow::executor::{WorkflowExecutor, WorkflowRunContext};
    use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};
    use futures::StreamExt;

    struct BlockingFlushSink {
        entered_count: AtomicUsize,
        entered: tokio::sync::Notify,
        gate: Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl BlockingFlushSink {
        async fn wait_until_entered(&self) {
            loop {
                let entered = self.entered.notified();
                if self.entered_count.load(Ordering::SeqCst) > 0 {
                    return;
                }
                entered.await;
            }
        }
    }

    #[async_trait::async_trait]
    impl RichEventSink for BlockingFlushSink {
        fn record(&self, _kind: bridge_core::orch::OrchEventKind) {}

        async fn flush(&self) -> Result<(), BridgeError> {
            self.entered_count.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_waiters();
            let gate = self
                .gate
                .lock()
                .unwrap()
                .take()
                .expect("flush is entered once");
            let _ = gate.await;
            Ok(())
        }
    }

    struct BlockingFlushFactory(Arc<BlockingFlushSink>);

    impl RichEventSinkFactory for BlockingFlushFactory {
        fn make(&self, _node: &bridge_core::ids::NodeId) -> Arc<dyn RichEventSink> {
            self.0.clone()
        }
    }

    for (prompt_open, suffix) in [(true, "open"), (false, "stream")] {
        let backend = Arc::new(WarmErrorBackend {
            error: warm_structured_failure(DiagnosticFailureClass::AgentProcess),
            prompt_open,
            releases: AtomicUsize::new(0),
            release_gate: Mutex::new(None),
            release_completed: tokio::sync::Notify::new(),
            cancels: AtomicUsize::new(0),
            cancel_completed: tokio::sync::Notify::new(),
        });
        let registry = FakeRegistry::with_entries(
            "a",
            vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
        );
        let sm = Arc::new(crate::session_manager::SessionManager::new(
            registry.clone(),
            std::time::Duration::from_secs(60),
        ));
        let parent_raw = format!("parent-flush-drop-{suffix}");
        let workflow_raw = format!("wf-flush-drop-{suffix}");
        let parent = ContextId::parse(&parent_raw).unwrap();
        let child =
            ContextId::parse(format!("{parent_raw}::workflow::{workflow_raw}::node::n1")).unwrap();
        let dispatcher = Arc::new(WarmWorkflowNodeDispatcher {
            sm: sm.clone(),
            parent,
            cwd: None,
        });
        let graph = Arc::new(WorkflowGraph {
            id: bridge_core::ids::WorkflowId::parse(&workflow_raw).unwrap(),
            nodes: vec![WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: bridge_core::ids::NodeId::parse("n1").unwrap(),
                agent: AgentId::parse("a").unwrap(),
                prompt_template: "{{input}}".into(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        });
        let (_allow_flush, flush_gate) = oneshot::channel();
        let sink = Arc::new(BlockingFlushSink {
            entered_count: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            gate: Mutex::new(Some(flush_gate)),
        });
        let context = WorkflowRunContext {
            make_rich_sink: Some(Arc::new(BlockingFlushFactory(sink.clone()))),
            ..WorkflowRunContext::default()
        };

        let run = tokio::spawn(async move {
            WorkflowExecutor::new(registry)
                .run_with_context_and_dispatcher(
                    graph,
                    "go".into(),
                    format!("run-flush-drop-{suffix}"),
                    tokio_util::sync::CancellationToken::new(),
                    context,
                    dispatcher,
                )
                .collect::<Vec<_>>()
                .await
        });
        sink.wait_until_entered().await;
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());

        assert_eq!(
            backend.wait_for_release_or_cancel().await,
            "release",
            "dropping during {suffix} error flush must retain the structured failure"
        );
        assert!(
            sm.status(&child).await.is_none(),
            "the poisoned warm child must not return to Idle ({suffix})"
        );
    }
}

#[tokio::test]
async fn warm_unary_and_streaming_expire_structured_backend_failures() {
    for (method, context, class) in [
        (
            methods::SEND_MESSAGE,
            "ctx-structured-unary",
            DiagnosticFailureClass::Transport,
        ),
        (
            methods::SEND_STREAMING_MESSAGE,
            "ctx-structured-streaming",
            DiagnosticFailureClass::Timeout,
        ),
    ] {
        let (srv, sm, backend) = warm_error_server(warm_structured_failure(class));
        let response = router(srv)
            .oneshot(post_request(
                method,
                json!({
                    "message": {
                        "contextId": context,
                        "text": "go",
                        "metadata": { "a2a-bridge.agent": "a" }
                    }
                }),
                "1.0",
            ))
            .await
            .unwrap();
        let _ = body_string(response).await;
        let context_id = ContextId::parse(context).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if backend.releases.load(Ordering::SeqCst) == 1
                    && sm.status(&context_id).await.is_none()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("structured-failure cleanup must settle");
        assert_eq!(backend.releases.load(Ordering::SeqCst), 1, "{method}");
    }
}

#[tokio::test]
async fn unary_structured_failure_returns_before_held_cleanup_then_settles_pending_once() {
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let (release_tx, release_rx) = oneshot::channel();
    let backend = Arc::new(WarmErrorBackend {
        error: warm_structured_failure(DiagnosticFailureClass::Transport),
        prompt_open: false,
        releases: AtomicUsize::new(0),
        release_gate: Mutex::new(Some(release_rx)),
        release_completed: tokio::sync::Notify::new(),
        cancels: AtomicUsize::new(0),
        cancel_completed: tokio::sync::Notify::new(),
    });
    let registry: Arc<dyn AgentRegistry> = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let coordinator = bridge_coordinator::Coordinator::new(
        Arc::new(crate::session_manager::SessionManager::new(
            registry.clone(),
            std::time::Duration::from_secs(60),
        )),
        None,
        Arc::new(std::collections::HashMap::new()),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
        registry,
        Arc::new(bridge_coordinator::clock::SystemClock),
        None,
        None,
        Arc::new(bridge_observ::NoopObserver),
        3,
    )
    .with_workflow_history(Ok(history.clone()));
    let server = Arc::new(InboundServer::from_coordinator(
        Arc::new(coordinator),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    let request = post_request(
        methods::SEND_MESSAGE,
        json!({
            "message": {
                "taskId": identity.execution_id.as_str(),
                "contextId": "ctx-held-cleanup",
                "text": "go",
                "metadata": {
                    "a2a-bridge.agent": "a",
                    "a2a-bridge.execution_id": identity.execution_id.as_str(),
                    "a2a-bridge.attempt_id": identity.attempt_id.as_str()
                }
            }
        }),
        "1.0",
    );

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        router(server).oneshot(request),
    )
    .await
    .expect("unary error delivery must not wait for held cleanup")
    .unwrap();
    let body = body_string(response).await;
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        value["error"]["data"]["deepest_cause"],
        "deepest sanitized cause"
    );
    assert!(
        !body.contains("bounded test failure"),
        "raw summary leaked: {body}"
    );
    let pending = history
        .attempt(&identity.attempt_id)
        .await
        .unwrap()
        .unwrap()
        .terminal
        .unwrap();
    assert_eq!(pending.cleanup_disposition, "pending");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while backend.releases.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detached owner must start the exact cleanup flight");
    assert_eq!(backend.releases.load(Ordering::SeqCst), 1);

    release_tx.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let settled = history
                .attempt(&identity.attempt_id)
                .await
                .unwrap()
                .unwrap()
                .terminal
                .unwrap();
            if settled.cleanup_disposition == "complete" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("detached cleanup must settle the exact pending row");
    assert_eq!(backend.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn queued_structured_error_beats_simultaneous_stream_receiver_close() {
    let context = ContextId::parse("ctx-ready-error-and-close").unwrap();
    let (srv, sm, backend) = warm_error_server(warm_structured_failure(
        DiagnosticFailureClass::AgentProcess,
    ));
    let routed = RoutedCall {
        task: TaskId::parse("task-ready-error-and-close").unwrap(),
        session: SessionId::parse("session-ready-error-and-close").unwrap(),
        parts: vec![Part { text: "go".into() }],
        target: RouteTarget::Local(AgentId::parse("a").unwrap()),
        default_route_deferred: false,
        auth: AuthContext::new(CallerId::parse("anon").unwrap()),
        overrides: None,
        traceparent: None,
        prompt_id: None,
        context_id: Some(context.clone()),
        fork_from: None,
        handoff_from: None,
        agent_explicit: false,
        session_cwd: None,
        liveness: Default::default(),
    };
    let diagnostic = direct_diagnostic_observer();
    let dispatch = warm_local_dispatch(
        &srv,
        &AgentId::parse("a").unwrap(),
        &routed,
        diagnostic.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    drop(rx);

    spawn_local_producer(&srv, routed, dispatch, diagnostic, tx, None, None);
    for _ in 0..100 {
        if backend.releases.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(backend.releases.load(Ordering::SeqCst), 1);
    assert!(sm.status(&context).await.is_none());
}

#[tokio::test]
async fn issue275_warm_cancel_reaches_only_nondefault_owner() {
    let a = FakeBackend::new();
    let b = FakeBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![
            (bare_entry("a"), a.clone() as Arc<dyn AgentBackend>),
            (bare_entry("b"), b.clone() as Arc<dyn AgentBackend>),
        ],
    );
    let coord = test_coordinator(
        registry,
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
    );
    let srv = Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    let context = ContextId::parse("ctx-warm-cancel").unwrap();
    let routed = RoutedCall {
        task: TaskId::parse("task-warm-cancel").unwrap(),
        session: SessionId::parse("session-warm-cancel").unwrap(),
        parts: vec![Part { text: "go".into() }],
        target: RouteTarget::Local(AgentId::parse("b").unwrap()),
        default_route_deferred: false,
        auth: AuthContext::new(CallerId::parse("anon").unwrap()),
        overrides: None,
        traceparent: None,
        prompt_id: None,
        context_id: Some(context.clone()),
        fork_from: None,
        handoff_from: None,
        agent_explicit: false,
        session_cwd: None,
        liveness: Default::default(),
    };

    let dispatch = warm_local_dispatch(
        &srv,
        &AgentId::parse("b").unwrap(),
        &routed,
        direct_diagnostic_observer(),
    )
    .await
    .unwrap()
    .unwrap();
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({"taskId":routed.task.as_str()}),
            "1.0",
        ))
        .await
        .unwrap();
    assert!(body_string(resp).await.contains("TASK_STATE_CANCELED"));
    assert!(b.cancelled.load(Ordering::SeqCst));
    assert!(!a.cancelled.load(Ordering::SeqCst));
    let stale = srv.warm_tasks.target(&routed.task).unwrap();
    b.cancelled.store(false, Ordering::SeqCst);
    let next = warm_local_dispatch(
        &srv,
        &AgentId::parse("b").unwrap(),
        &routed,
        direct_diagnostic_observer(),
    )
    .await
    .unwrap()
    .unwrap();
    drop(dispatch);
    assert!(srv.warm_tasks.target(&routed.task).is_some());
    let _ = stale.cancel(srv.session_manager()).await;
    assert!(!b.cancelled.load(Ordering::SeqCst));
    drop(next);
    assert!(srv.warm_tasks.target(&routed.task).is_none());
}

#[tokio::test]
async fn warm_dispatch_turn_id_failure_returns_session_to_idle_before_backend_prompt() {
    let backend = Arc::new(InboundObserverBackend::default());
    let srv = build(backend.clone(), Arc::new(AlwaysGrant));
    let context = ContextId::parse("ctx-turn-id-failure").unwrap();
    let routed = RoutedCall {
        task: TaskId::parse("task-turn-id-failure").unwrap(),
        session: SessionId::parse("session-turn-id-failure").unwrap(),
        parts: vec![Part { text: "go".into() }],
        target: RouteTarget::Local(AgentId::parse("kiro").unwrap()),
        default_route_deferred: false,
        auth: AuthContext::new(CallerId::parse("anon").unwrap()),
        overrides: None,
        traceparent: None,
        prompt_id: None,
        context_id: Some(context.clone()),
        fork_from: None,
        handoff_from: None,
        agent_explicit: false,
        session_cwd: None,
        liveness: Default::default(),
    };

    let result = warm_local_dispatch_with_turn_id_minter(
        &srv,
        &AgentId::parse("kiro").unwrap(),
        &routed,
        direct_diagnostic_observer(),
        || Err(BridgeError::IdentityUnavailable),
    )
    .await
    .expect("warm context selects warm path");
    assert!(matches!(result, Err(BridgeError::IdentityUnavailable)));
    assert!(backend.prompts.lock().unwrap().is_empty());

    let sm = srv.session_manager().clone();
    for _ in 0..100 {
        if sm
            .status(&context)
            .await
            .is_some_and(|status| status.state == "idle")
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(sm.status(&context).await.unwrap().state, "idle");
    let turn = sm.checkout_existing_turn(&context).await.unwrap();
    sm.finish_turn(&context, turn.generation, &turn.op).await;
}

#[tokio::test]
async fn ready_usage_burst_cannot_starve_inbound_disconnect() {
    struct ReadyUsageBurstBackend {
        updates: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for ReadyUsageBurstBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
            }));
            Ok(Box::pin(futures::StreamExt::chain(
                ready,
                futures::stream::pending(),
            )))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    let observer = Arc::new(RecordingObserver::default());
    let updates = Arc::new(AtomicUsize::new(0));
    let backend = Arc::new(ReadyUsageBurstBackend {
        updates: updates.clone(),
    });
    let srv = build_with_observer(
        backend.clone(),
        Arc::new(AlwaysGrant),
        observer.clone() as Arc<dyn bridge_core::ports::Observer>,
    );
    let dispatch = LocalDispatch {
        usage: None,
        backend,
        session: SessionId::parse("ctx-ready-usage-disconnect-g0").unwrap(),
        seed: None,
        injects: Vec::new(),
        turn_meta: None,
        guard: None,
        lease: None,
        warm_guard: None,
        obs_ctx: bridge_core::ports::TurnContext {
            turn_id: bridge_core::ids::TurnId::parse("turn-ready-usage-disconnect").unwrap(),
            session_id: ContextId::parse("ready-usage-disconnect").unwrap(),
            task_id: Some(TaskId::parse("task-ready-usage-disconnect").unwrap()),
            workflow: None,
            node: None,
            attempt: 0,
            agent: "a".to_string(),
            model: None,
            effort: None,
            mode: None,
            prompt_id: None,
            traceparent: None,
        },
        abort: tokio_util::sync::CancellationToken::new(),
    };
    let routed = RoutedCall {
        task: TaskId::parse("task-ready-usage-disconnect").unwrap(),
        session: SessionId::parse("session-ready-usage-disconnect").unwrap(),
        parts: vec![Part { text: "go".into() }],
        target: RouteTarget::Local(AgentId::parse("a").unwrap()),
        default_route_deferred: false,
        auth: AuthContext::new(CallerId::parse("anon").unwrap()),
        overrides: None,
        traceparent: None,
        prompt_id: None,
        context_id: Some(ContextId::parse("ready-usage-disconnect").unwrap()),
        fork_from: None,
        handoff_from: None,
        agent_explicit: false,
        session_cwd: None,
        liveness: Default::default(),
    };
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    drop(rx);

    spawn_local_producer(
        &srv,
        routed,
        dispatch,
        direct_diagnostic_observer(),
        tx,
        None,
        None,
    );
    wait_until(|| {
        observer.snapshot().iter().any(|event| {
            matches!(
                event,
                RecordedObsEvent::Finish {
                    outcome: bridge_core::ports::TurnOutcome::Canceled,
                    ..
                }
            )
        })
    })
    .await;

    let consumed = updates.load(Ordering::SeqCst);
    let max_allowed = 1 + bridge_core::translator::MAX_POST_DISCONNECT_READY_UPDATES;
    assert!(
            consumed <= max_allowed,
            "bounded post-disconnect ready drain must stop at or before {max_allowed} raw updates (consumed {consumed})"
        );
}

#[tokio::test]
async fn production_warm_workflow_with_correlation_task_uses_in_memory_observer() {
    use bridge_workflow::executor::{WorkflowExecutor, WorkflowRunContext};
    use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};

    struct FixedDiagnosticFactory(Arc<dyn DiagnosticObserver>);
    impl DiagnosticObserverFactory for FixedDiagnosticFactory {
        fn make(
            &self,
            _node: &bridge_core::ids::NodeId,
            _attempt: u32,
        ) -> Arc<dyn DiagnosticObserver> {
            self.0.clone()
        }
    }

    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry.clone(),
        std::time::Duration::from_secs(60),
    ));
    let observer = direct_diagnostic_observer();
    let context = WorkflowRunContext {
        task_id: Some(TaskId::parse("correlation-only-warm-workflow").unwrap()),
        ..WorkflowRunContext::default()
    };
    let graph = Arc::new(WorkflowGraph {
        id: bridge_core::ids::WorkflowId::parse("wf-observed").unwrap(),
        nodes: vec![WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: bridge_core::ids::NodeId::parse("n1").unwrap(),
            agent: AgentId::parse("a").unwrap(),
            prompt_template: "{{input}}".into(),
            inputs: vec![],
            retry: None,
            harvest_sanitization: None,
        }],
        panel: None,
        controls: None,
    });
    let dispatcher = Arc::new(WarmWorkflowNodeDispatcher {
        sm,
        parent: ContextId::parse("parent-observed").unwrap(),
        cwd: None,
    });

    let events = WorkflowExecutor::new(registry.clone())
        .run_with_diagnostic_context_and_dispatcher(
            graph,
            "go".into(),
            "run-observed".into(),
            tokio_util::sync::CancellationToken::new(),
            WorkflowDiagnosticContext::new(
                context,
                Arc::new(FixedDiagnosticFactory(observer.clone())),
            ),
            dispatcher,
        )
        .collect::<Vec<_>>()
        .await;
    assert!(events.iter().all(Result::is_ok));

    let resolutions = registry.observed();
    let prompts = backend.diagnostics();
    assert_eq!(resolutions.len(), 1);
    assert_eq!(prompts.len(), 1);
    assert!(Arc::ptr_eq(&resolutions[0], &observer));
    assert!(Arc::ptr_eq(&prompts[0], &observer));
}

#[tokio::test]
async fn streaming_producer_pre_cancelled_abort_never_prompts() {
    let (srv, _sm, _backend) = seed_test_server();
    let abort = tokio_util::sync::CancellationToken::new();
    abort.cancel();
    let dispatch = LocalDispatch {
        usage: None,
        backend: Arc::new(PanicBackend),
        session: SessionId::parse("ctx-streaming-pre-cancel-g0").unwrap(),
        seed: None,
        injects: Vec::new(),
        turn_meta: None,
        guard: None,
        lease: None,
        warm_guard: None,
        obs_ctx: bridge_core::ports::TurnContext {
            turn_id: bridge_core::ids::TurnId::parse("turn-pre-cancel").unwrap(),
            session_id: ContextId::parse("streaming-pre-cancel").unwrap(),
            task_id: Some(TaskId::parse("task-streaming-pre-cancel").unwrap()),
            workflow: None,
            node: None,
            attempt: 0,
            agent: "a".to_string(),
            model: None,
            effort: None,
            mode: None,
            prompt_id: None,
            traceparent: None,
        },
        abort,
    };
    let routed = RoutedCall {
        task: TaskId::parse("task-streaming-pre-cancel").unwrap(),
        session: SessionId::parse("session-task-streaming-pre-cancel").unwrap(),
        parts: vec![Part { text: "hi".into() }],
        target: RouteTarget::Local(AgentId::parse("a").unwrap()),
        default_route_deferred: false,
        auth: AuthContext::new(CallerId::parse("anon").unwrap()),
        overrides: None,
        traceparent: None,
        prompt_id: None,
        context_id: Some(ContextId::parse("streaming-pre-cancel").unwrap()),
        fork_from: None,
        handoff_from: None,
        agent_explicit: false,
        session_cwd: None,
        liveness: Default::default(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);

    spawn_local_producer(
        &srv,
        routed,
        dispatch,
        direct_diagnostic_observer(),
        tx,
        None,
        None,
    );

    let ev = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .expect("producer should emit a terminal promptly")
        .expect("producer channel should remain open until terminal")
        .expect("terminal event should not be an error");
    assert_eq!(ev.outcome(), Some(TaskOutcome::Canceled));
    assert!(
        rx.recv().await.is_none(),
        "producer should close after the canceled terminal"
    );
}

#[tokio::test]
async fn local_producer_disconnect_records_canceled_with_usage_finalized() {
    let observer = std::sync::Arc::new(RecordingObserver::default());
    let backend = std::sync::Arc::new(UsageThenIdleBackend);
    let srv = build_with_observer(
        backend.clone(),
        Arc::new(AlwaysGrant),
        observer.clone() as Arc<dyn bridge_core::ports::Observer>,
    );
    let abort = tokio_util::sync::CancellationToken::new();
    let dispatch = LocalDispatch {
        usage: None,
        backend: backend.clone() as Arc<dyn AgentBackend>,
        session: SessionId::parse("ctx-streaming-disconnect-g0").unwrap(),
        seed: None,
        injects: Vec::new(),
        turn_meta: None,
        guard: None,
        lease: None,
        warm_guard: None,
        obs_ctx: bridge_core::ports::TurnContext {
            turn_id: bridge_core::ids::TurnId::parse("turn-streaming-disconnect").unwrap(),
            session_id: ContextId::parse("streaming-disconnect").unwrap(),
            task_id: Some(TaskId::parse("task-streaming-disconnect").unwrap()),
            workflow: None,
            node: None,
            attempt: 0,
            agent: "a".to_string(),
            model: None,
            effort: None,
            mode: None,
            prompt_id: None,
            traceparent: None,
        },
        abort,
    };
    let routed = RoutedCall {
        task: TaskId::parse("task-streaming-disconnect").unwrap(),
        session: SessionId::parse("session-task-streaming-disconnect").unwrap(),
        parts: vec![Part { text: "hi".into() }],
        target: RouteTarget::Local(AgentId::parse("a").unwrap()),
        default_route_deferred: false,
        auth: AuthContext::new(CallerId::parse("anon").unwrap()),
        overrides: None,
        traceparent: None,
        prompt_id: None,
        context_id: Some(ContextId::parse("streaming-disconnect").unwrap()),
        fork_from: None,
        handoff_from: None,
        agent_explicit: false,
        session_cwd: None,
        liveness: Default::default(),
    };
    let (tx, rx) = tokio::sync::mpsc::channel(64);

    spawn_local_producer(
        &srv,
        routed,
        dispatch,
        direct_diagnostic_observer(),
        tx,
        None,
        None,
    );

    wait_until(|| {
        matches!(
            observer.snapshot().first(),
            Some(RecordedObsEvent::Start(_))
        )
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    drop(rx);

    wait_until(|| {
        let events = observer.snapshot();
        matches!(
            events.as_slice(),
            [
                RecordedObsEvent::Start(_),
                RecordedObsEvent::Finish { .. },
                RecordedObsEvent::UsageFinalized { .. }
            ]
        )
    })
    .await;

    let events = observer.snapshot();
    assert_eq!(
        events.len(),
        3,
        "disconnect should emit exactly three relevant events"
    );
    assert!(matches!(events[0], RecordedObsEvent::Start(_)));
    assert!(matches!(
        events[1],
        RecordedObsEvent::Finish {
            outcome: bridge_core::ports::TurnOutcome::Canceled,
            ..
        }
    ));
    assert!(matches!(events[2], RecordedObsEvent::UsageFinalized { .. }));
}

#[tokio::test]
async fn inbound_disconnect_without_usage_emits_explicit_no_usage() {
    let observer = std::sync::Arc::new(RecordingObserver::default());
    let backend = std::sync::Arc::new(NoUsageIdleBackend);
    let srv = build_with_observer(
        backend.clone() as Arc<dyn AgentBackend>,
        Arc::new(AlwaysGrant),
        observer.clone() as Arc<dyn bridge_core::ports::Observer>,
    );
    let abort = tokio_util::sync::CancellationToken::new();
    let dispatch = LocalDispatch {
        usage: None,
        backend: backend.clone() as Arc<dyn AgentBackend>,
        session: SessionId::parse("ctx-streaming-no-usage-disconnect-g0").unwrap(),
        seed: None,
        injects: Vec::new(),
        turn_meta: None,
        guard: None,
        lease: None,
        warm_guard: None,
        obs_ctx: bridge_core::ports::TurnContext {
            turn_id: bridge_core::ids::TurnId::parse("turn-streaming-no-usage-disconnect").unwrap(),
            session_id: ContextId::parse("streaming-no-usage-disconnect").unwrap(),
            task_id: Some(TaskId::parse("task-streaming-no-usage-disconnect").unwrap()),
            workflow: None,
            node: None,
            attempt: 0,
            agent: "a".to_string(),
            model: None,
            effort: None,
            mode: None,
            prompt_id: None,
            traceparent: None,
        },
        abort,
    };
    let routed = RoutedCall {
        task: TaskId::parse("task-streaming-no-usage-disconnect").unwrap(),
        session: SessionId::parse("session-task-streaming-no-usage-disconnect").unwrap(),
        parts: vec![Part { text: "hi".into() }],
        target: RouteTarget::Local(AgentId::parse("a").unwrap()),
        default_route_deferred: false,
        auth: AuthContext::new(CallerId::parse("anon").unwrap()),
        overrides: None,
        traceparent: None,
        prompt_id: None,
        context_id: Some(ContextId::parse("streaming-no-usage-disconnect").unwrap()),
        fork_from: None,
        handoff_from: None,
        agent_explicit: false,
        session_cwd: None,
        liveness: Default::default(),
    };
    let (tx, rx) = tokio::sync::mpsc::channel(64);

    spawn_local_producer(
        &srv,
        routed,
        dispatch,
        direct_diagnostic_observer(),
        tx,
        None,
        None,
    );

    wait_until(|| {
        matches!(
            observer.snapshot().first(),
            Some(RecordedObsEvent::Start(_))
        )
    })
    .await;
    drop(rx);

    wait_until(|| {
        let events = observer.snapshot();
        matches!(
            events.as_slice(),
            [
                RecordedObsEvent::Start(_),
                RecordedObsEvent::Finish { .. },
                RecordedObsEvent::UsageFinalized { .. }
            ]
        )
    })
    .await;

    let events = observer.snapshot();
    assert!(matches!(
        events[1],
        RecordedObsEvent::Finish {
            outcome: bridge_core::ports::TurnOutcome::Canceled,
            ..
        }
    ));
    assert!(matches!(
        events[2],
        RecordedObsEvent::UsageFinalized {
            has_usage: false,
            ..
        }
    ));
}

/// Backend that immediately yields many Text events then Done, designed to saturate
/// a small-capacity channel so that `tx.send(ev).await` fails when the receiver is
/// dropped while a send is in-flight.
struct BurstTextBackend {
    count: usize,
}
#[async_trait::async_trait]
impl AgentBackend for BurstTextBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let count = self.count;
        Ok(Box::pin(async_stream::stream! {
            for i in 0..count {
                yield Ok(Update::Text(format!("chunk-{i}")));
            }
            yield Ok(Update::Done { stop_reason: "end_turn".into() , prefix_attestation: Default::default()});
        }))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

#[tokio::test]
async fn local_producer_send_error_emits_exactly_one_turn_finished_canceled() {
    // Use a burst backend and a 1-capacity channel so that the producer stalls on
    // tx.send when the channel is full. Dropping rx while the send is in-flight
    // exercises the tx.send().is_err() return path (Fix 3).
    let observer = std::sync::Arc::new(RecordingObserver::default());
    let backend = std::sync::Arc::new(BurstTextBackend { count: 64 });
    let srv = build_with_observer(
        backend.clone() as Arc<dyn AgentBackend>,
        Arc::new(AlwaysGrant),
        observer.clone() as Arc<dyn bridge_core::ports::Observer>,
    );
    let abort = tokio_util::sync::CancellationToken::new();
    let obs_ctx = bridge_core::ports::TurnContext {
        turn_id: bridge_core::ids::TurnId::parse("turn-send-err").unwrap(),
        session_id: ContextId::parse("send-err").unwrap(),
        task_id: Some(TaskId::parse("task-send-err").unwrap()),
        workflow: None,
        node: None,
        attempt: 0,
        agent: "kiro".to_string(),
        model: None,
        effort: None,
        mode: None,
        prompt_id: None,
        traceparent: None,
    };
    let dispatch = LocalDispatch {
        usage: None,
        backend: backend.clone() as Arc<dyn AgentBackend>,
        session: SessionId::parse("send-err-g0").unwrap(),
        seed: None,
        injects: Vec::new(),
        turn_meta: None,
        guard: None,
        lease: None,
        warm_guard: None,
        obs_ctx,
        abort,
    };
    let routed = RoutedCall {
        task: TaskId::parse("task-send-err").unwrap(),
        session: SessionId::parse("session-send-err").unwrap(),
        parts: vec![Part { text: "hi".into() }],
        target: RouteTarget::Local(AgentId::parse("kiro").unwrap()),
        default_route_deferred: false,
        auth: AuthContext::new(bridge_core::ids::CallerId::parse("anon").unwrap()),
        overrides: None,
        traceparent: None,
        prompt_id: None,
        context_id: Some(ContextId::parse("send-err").unwrap()),
        fork_from: None,
        handoff_from: None,
        agent_explicit: false,
        session_cwd: None,
        liveness: Default::default(),
    };
    // Capacity=1: first tx.send succeeds, second blocks → dropping rx makes it fail.
    let (tx, rx) = tokio::sync::mpsc::channel(1);

    spawn_local_producer(
        &srv,
        routed,
        dispatch,
        direct_diagnostic_observer(),
        tx,
        None,
        None,
    );

    // Wait for TurnStarted so the producer is running, then drop the receiver.
    wait_until(|| {
        matches!(
            observer.snapshot().first(),
            Some(RecordedObsEvent::Start(_))
        )
    })
    .await;
    drop(rx);

    // Wait for exactly one TurnFinished(Canceled) to appear (from any exit path).
    wait_until(|| {
        observer.snapshot().iter().any(|e| {
            matches!(
                e,
                RecordedObsEvent::Finish {
                    outcome: bridge_core::ports::TurnOutcome::Canceled,
                    ..
                }
            )
        })
    })
    .await;

    let events = observer.snapshot();
    let finish_count = events
        .iter()
        .filter(|e| matches!(e, RecordedObsEvent::Finish { .. }))
        .count();
    assert_eq!(
        finish_count, 1,
        "exactly one TurnFinished must be emitted; got: {finish_count}"
    );
    assert!(
        matches!(
            events
                .iter()
                .find(|e| matches!(e, RecordedObsEvent::Finish { .. })),
            Some(RecordedObsEvent::Finish {
                outcome: bridge_core::ports::TurnOutcome::Canceled,
                ..
            })
        ),
        "TurnFinished outcome must be Canceled"
    );
}

#[tokio::test]
async fn unary_producer_pre_cancelled_abort_never_prompts() {
    let ctx = ContextId::parse("unary-pre-cancel").unwrap();
    let backend = Arc::new(PanicBackend) as Arc<dyn AgentBackend>;
    let registry = FakeRegistry::with_entries("a", vec![(bare_entry("a"), backend)]);
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry.clone() as Arc<dyn AgentRegistry>,
        std::time::Duration::from_secs(60),
    ));
    let store = Arc::new(ForceClearOnWarmPutStore::new(sm.clone(), ctx.clone()));
    let coord = coordinator_with_sm(
        sm,
        registry as Arc<dyn AgentRegistry>,
        store,
        Arc::new(AutoApprove),
        None,
    );
    let srv = Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));

    let resp = router(srv)
            .oneshot(post_request(
                methods::SEND_MESSAGE,
                json!({ "message": { "contextId": ctx.as_str(), "text": "hi", "metadata": { "a2a-bridge.agent": "a" } } }),
                "1.0",
            ))
            .await
            .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["result"]["task"]["state"], "TASK_STATE_CANCELED");
}

// ---- #47: a served unary turn records TurnStarted / TurnFinished / UsageFinalized ----

/// A history-backed single-agent (`a`) server whose coordinator records turn
/// telemetry into the returned observer. `store` is built over the session manager,
/// so a test can force-reset the turn's context from inside dispatch.
fn unary_observed_server(
    backend: Arc<dyn AgentBackend>,
    store: impl FnOnce(Arc<crate::session_manager::SessionManager>) -> Arc<dyn SessionStore>,
) -> (Arc<InboundServer>, Arc<RecordingObserver>) {
    let registry = FakeRegistry::with_entries("a", vec![(bare_entry("a"), backend)]);
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry.clone() as Arc<dyn AgentRegistry>,
        std::time::Duration::from_secs(60),
    ));
    let observer = Arc::new(RecordingObserver::default());
    let coord = coordinator_with_sm_observed(
        sm.clone(),
        registry as Arc<dyn AgentRegistry>,
        store(sm),
        Arc::new(AutoApprove),
        None,
        observer.clone() as Arc<dyn bridge_core::ports::Observer>,
    );
    let srv = Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    (srv, observer)
}

/// `SendMessage` params for `agent`; a `context` makes it a warm-session turn.
fn unary_agent_msg(agent: &str, context: Option<&str>) -> Value {
    let mut message = json!({ "text": "go", "metadata": { "a2a-bridge.agent": agent } });
    if let Some(context) = context {
        message["contextId"] = json!(context);
    }
    json!({ "message": message })
}

async fn send_unary(srv: &Arc<InboundServer>, params: Value) -> Value {
    let resp = router(srv.clone())
        .oneshot(post_request(methods::SEND_MESSAGE, params, "1.0"))
        .await
        .unwrap();
    serde_json::from_str(&body_string(resp).await).unwrap()
}

/// `events` hold exactly one turn's `[Start, Finish, UsageFinalized]`, in that order
/// and for the same turn. Returns its outcome and finalized `(has_usage, used)`.
fn single_unary_turn(
    events: &[RecordedObsEvent],
) -> (bridge_core::ports::TurnOutcome, bool, Option<u64>) {
    match events {
        [RecordedObsEvent::Start(start), RecordedObsEvent::Finish {
            ctx: finished,
            outcome,
        }, RecordedObsEvent::UsageFinalized {
            ctx: finalized,
            has_usage,
            used,
        }] => {
            assert_eq!(finished, start, "TurnFinished must be for the started turn");
            assert_eq!(
                finalized, start,
                "UsageFinalized must be for the started turn"
            );
            (outcome.clone(), *has_usage, *used)
        }
        other => panic!("expected exactly [Start, Finish, UsageFinalized], got {other:?}"),
    }
}

fn usage_update(used: u64) -> Result<Update, BridgeError> {
    Ok(Update::Usage(UsageSnapshot {
        used: Some(used),
        size: Some(1000),
        cost: None,
        terminal: None,
        at_ms: 0,
    }))
}

/// Usage before and after the turn's text: the second snapshot is the turn's last.
struct TwoUsageBackend;

#[async_trait::async_trait]
impl AgentBackend for TwoUsageBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        Ok(Box::pin(tokio_stream::iter(vec![
            usage_update(100),
            Ok(Update::Text("ok".into())),
            usage_update(123),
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

/// Reports usage, signals `parked` once the consumer has polled past it, then never
/// finishes: a unary request that is still mid-turn when its caller goes away.
struct UsageThenParkedBackend {
    parked: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl AgentBackend for UsageThenParkedBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let parked = self.parked.clone();
        Ok(Box::pin(async_stream::stream! {
            yield usage_update(123);
            parked.notify_one();
            futures::future::pending::<()>().await;
        }))
    }

    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

#[tokio::test]
async fn unary_turn_records_start_finish_and_last_usage_once() {
    let (srv, observer) =
        unary_observed_server(
            Arc::new(TwoUsageBackend),
            |_| Arc::new(FakeStore::default()),
        );

    // Refused before dispatch (unknown agent): no turn started, nothing recorded.
    let refused = send_unary(&srv, unary_agent_msg("ghost", None)).await;
    assert!(refused["error"].is_object(), "{refused}");
    assert_eq!(observer.snapshot(), Vec::new());

    // A cold turn, then a warm-session turn: each records exactly one triple.
    for context in [None, Some("unary-metrics-warm")] {
        let v = send_unary(&srv, unary_agent_msg("a", context)).await;
        assert_eq!(v["result"]["task"]["state"], "TASK_STATE_COMPLETED", "{v}");
        assert_eq!(v["result"]["artifact"]["text"], "ok");
        let events = observer.0.lock().unwrap().drain(..).collect::<Vec<_>>();
        assert_eq!(
            single_unary_turn(&events),
            (bridge_core::ports::TurnOutcome::Success, true, Some(123)),
            "context {context:?}"
        );
    }
}

#[tokio::test]
async fn unary_failed_turn_records_failed_once() {
    let (srv, observer) = unary_observed_server(NoDoneBackend::new(vec!["partial"]), |_| {
        Arc::new(FakeStore::default())
    });

    let v = send_unary(&srv, unary_agent_msg("a", None)).await;
    assert!(
        v["error"].is_object(),
        "a missing terminal fails the turn: {v}"
    );
    assert_eq!(
        single_unary_turn(&observer.snapshot()),
        (
            bridge_core::ports::TurnOutcome::Failed(bridge_core::ports::FailureClass::Other),
            false,
            None
        )
    );
}

#[tokio::test]
async fn unary_force_reset_abort_records_canceled_once() {
    let ctx = ContextId::parse("unary-metrics-abort").unwrap();
    let (srv, observer) = unary_observed_server(Arc::new(PanicBackend), |sm| {
        Arc::new(ForceClearOnWarmPutStore::new(sm, ctx.clone()))
    });

    let v = send_unary(&srv, unary_agent_msg("a", Some(ctx.as_str()))).await;
    assert_eq!(v["result"]["task"]["state"], "TASK_STATE_CANCELED", "{v}");
    assert_eq!(
        single_unary_turn(&observer.snapshot()),
        (bridge_core::ports::TurnOutcome::Canceled, false, None)
    );
}

#[tokio::test]
async fn unary_request_dropped_mid_turn_records_canceled_once() {
    let parked = Arc::new(tokio::sync::Notify::new());
    let (srv, observer) = unary_observed_server(
        Arc::new(UsageThenParkedBackend {
            parked: parked.clone(),
        }),
        |_| Arc::new(FakeStore::default()),
    );

    // Client disconnect: the server drops the in-flight handler future.
    let request = router(srv).oneshot(post_request(
        methods::SEND_MESSAGE,
        unary_agent_msg("a", None),
        "1.0",
    ));
    tokio::select! {
        _ = request => panic!("a parked turn must not answer"),
        _ = parked.notified() => {}
    }

    // Nothing settles later into a second record.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(
        single_unary_turn(&observer.snapshot()),
        (bridge_core::ports::TurnOutcome::Canceled, true, Some(123))
    );
}

// ---- Activity liveness I3: TaskLiveness and per-request knobs ----

/// Stands in for the ACP backend at the heartbeat seam. It registers each prompted turn on
/// the board under the liveness request staged for it (with one open tool, resolved through
/// the real tracker), then parks until released. Its stream dropping mid-turn is the moment
/// the ACP driver sends `session/cancel` to the agent: bridge-acp's
/// `a_watched_turn_has_no_default_work_cutoff_and_is_cancelled_when_its_consumer_leaves`
/// proves that half against its fake agent.
struct HeartbeatStubBackend {
    board: Arc<TurnLivenessBoard>,
    staged: Mutex<Option<TurnLivenessRequestV1>>,
    requests: Mutex<Vec<TurnLivenessRequestV1>>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    cancelled: Arc<tokio::sync::Notify>,
}

impl HeartbeatStubBackend {
    fn new(board: Arc<TurnLivenessBoard>) -> Arc<Self> {
        Arc::new(Self {
            board,
            staged: Mutex::new(None),
            requests: Mutex::new(Vec::new()),
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            cancelled: Arc::new(tokio::sync::Notify::new()),
        })
    }

    fn requests(&self) -> Vec<TurnLivenessRequestV1> {
        self.requests.lock().unwrap().clone()
    }
}

struct StubTurnProbe(bridge_core::turn_liveness::TurnLivenessTracker);

impl bridge_core::turn_liveness::TurnLivenessProbeV1 for StubTurnProbe {
    fn snapshot(&self) -> bridge_core::turn_liveness::TurnLivenessSnapshotV1 {
        self.0.snapshot(90_000, "kiro")
    }
}

/// The stub's in-flight turn: dropped unfinished, it is cancelled.
struct StubTurn {
    registration: Option<bridge_core::turn_liveness::TurnLivenessRegistrationV1>,
    cancelled: Arc<tokio::sync::Notify>,
    finished: bool,
}

impl Drop for StubTurn {
    fn drop(&mut self) {
        if !self.finished {
            self.cancelled.notify_one();
        }
    }
}

#[async_trait::async_trait]
impl AgentBackend for HeartbeatStubBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        use bridge_core::turn_liveness::{
            resolve_turn_liveness_v1, ToolCallPhaseV1, ToolObservationV1, TurnActivityV1,
            TurnLivenessTracker,
        };
        let request = self.staged.lock().unwrap().take().unwrap_or_default();
        self.requests.lock().unwrap().push(request.clone());
        let mut tracker = TurnLivenessTracker::new(resolve_turn_liveness_v1(&request, None));
        tracker.observe(
            30_000,
            TurnActivityV1::Tool(ToolObservationV1 {
                raw_id: "tool-1",
                status: Some(ToolCallPhaseV1::InProgress),
                title: Some("cargo test"),
                kind: Some("execute"),
            }),
        );
        let registration = request.observer_key.clone().map(|key| {
            self.board
                .register(key, "turn-stub", Arc::new(StubTurnProbe(tracker)))
        });
        let (started, release) = (self.started.clone(), self.release.clone());
        let cancelled = self.cancelled.clone();
        Ok(Box::pin(async_stream::stream! {
            let mut turn = StubTurn { registration, cancelled, finished: false };
            started.notify_one();
            release.notified().await;
            turn.finished = true;
            drop(turn.registration.take());
            yield Ok(Update::Text("done".into()));
            yield Ok(Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            });
        }))
    }

    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }

    async fn configure_turn(&self, _s: &SessionId, meta: TurnMeta) {
        *self.staged.lock().unwrap() = Some(meta.liveness);
    }

    async fn configure_turn_liveness(&self, _s: &SessionId, liveness: TurnLivenessRequestV1) {
        *self.staged.lock().unwrap() = Some(liveness);
    }
}

fn liveness_server(
    backend: Arc<dyn AgentBackend>,
    board: Arc<TurnLivenessBoard>,
    auth: Arc<dyn AuthMiddleware>,
) -> Arc<InboundServer> {
    let coord = test_coordinator(
        FakeRegistry::single("kiro", backend),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
    );
    Arc::new(
        InboundServer::from_coordinator(
            coord,
            Arc::new(AlwaysKiro),
            auth,
            "http://localhost:8080",
            Arc::new(NoDelegation),
            "kiro",
        )
        .with_liveness_board(board),
    )
}

/// A unary `SendMessage` the way `a2a-bridge submit` sends it: task id = execution id.
fn liveness_unary_msg(identity: &bridge_core::ids::AttemptIdentity, extra: Value) -> Value {
    let mut metadata = json!({
        "a2a-bridge.execution_id": identity.execution_id.as_str(),
        "a2a-bridge.attempt_id": identity.attempt_id.as_str(),
    });
    for (key, value) in extra.as_object().unwrap() {
        metadata[key] = value.clone();
    }
    json!({ "message": {
            "taskId": identity.execution_id.as_str(),
            "text": "go",
            "metadata": metadata,
        } })
}

async fn task_liveness_response(srv: Arc<InboundServer>, task: &str) -> (StatusCode, Value) {
    let response = router(srv)
        .oneshot(post_request(
            "TaskLiveness",
            json!({ "taskId": task }),
            "1.0",
        ))
        .await
        .unwrap();
    let status = response.status();
    let body = body_string(response).await;
    (status, serde_json::from_str(&body).unwrap())
}

async fn notified_within(notify: &tokio::sync::Notify, what: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(10), notify.notified())
        .await
        .unwrap_or_else(|_| panic!("{what}"));
}

/// I3: `TaskLiveness` returns the open tool of an in-flight unary turn under its task id
/// (the execution id), `TaskNotFound` while no turn is in flight, and requires auth.
#[tokio::test]
async fn task_liveness_reports_an_in_flight_turn_and_task_not_found_when_idle() {
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let srv = liveness_server(stub.clone(), board.clone(), Arc::new(AlwaysGrant));
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = identity.execution_id.as_str().to_owned();

    let (status, idle) = task_liveness_response(srv.clone(), &task).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(idle["error"]["message"], "task not found");

    let request = tokio::spawn({
        let srv = srv.clone();
        let params = liveness_unary_msg(&identity, json!({}));
        async move { send_unary(&srv, params).await }
    });
    notified_within(&stub.started, "the unary turn never started").await;

    let (status, live) = task_liveness_response(srv.clone(), &task).await;
    assert_eq!(status, StatusCode::OK, "{live}");
    let turns: Vec<bridge_core::turn_liveness::TurnLivenessSnapshotV1> =
        serde_json::from_value(live["result"]["turns"].clone()).unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].turn_id, "turn-stub");
    assert_eq!(turns[0].open_tool_count, 1);
    assert_eq!(turns[0].open_tools[0].title, "cargo test");
    assert_eq!(turns[0].open_tools[0].kind, "execute");
    assert_eq!(turns[0].open_tools[0].age_ms, 60_000);
    assert!(turns[0].paused);
    assert!(
        task_liveness_response(srv.clone(), identity.attempt_id.as_str())
            .await
            .1["error"]
            .is_object(),
        "the turn is keyed by the execution id, not the attempt id"
    );

    let refusing = liveness_server(stub.clone(), board.clone(), Arc::new(RejectAuth));
    let (_, refused) = task_liveness_response(refusing, &task).await;
    assert!(refused.get("result").is_none(), "{refused}");
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("auth required"));

    stub.release.notify_one();
    let response = request.await.unwrap();
    assert_eq!(response["result"]["task"]["state"], "TASK_STATE_COMPLETED");
    let (_, after) = task_liveness_response(srv, &task).await;
    assert_eq!(after["error"]["message"], "task not found");
}

/// I3: a unary turn sent with `client_watching=true` is staged watched (no default work
/// cutoff) and, when its client disconnects, the server drops the turn's stream, which is
/// what cancels the ACP prompt. Without the flag the turn stays unwatched (2 h cutoff).
#[tokio::test]
async fn a_watched_unary_turn_dies_with_its_client() {
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let srv = liveness_server(stub.clone(), board.clone(), Arc::new(AlwaysGrant));
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = identity.execution_id.as_str().to_owned();

    let mut request = Box::pin(router(srv.clone()).oneshot(post_request(
        methods::SEND_MESSAGE,
        liveness_unary_msg(&identity, json!({ "a2a-bridge.client_watching": "true" })),
        "1.0",
    )));
    tokio::select! {
        _ = &mut request => panic!("a parked turn must not answer"),
        _ = stub.started.notified() => {}
    }
    assert_eq!(
        board.snapshot(&task)[0].work_cutoff_ms,
        None,
        "a watched turn has no default work cutoff"
    );
    // Client disconnect: the server drops the in-flight handler future.
    drop(request);
    notified_within(&stub.cancelled, "the disconnect did not end the turn").await;
    assert!(board.snapshot(&task).is_empty());
    assert_eq!(
        stub.requests(),
        vec![TurnLivenessRequestV1 {
            client_watching: true,
            observer_key: Some(task.clone()),
            ..TurnLivenessRequestV1::default()
        }]
    );

    let unwatched = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let request = tokio::spawn({
        let srv = srv.clone();
        let params = liveness_unary_msg(&unwatched, json!({}));
        async move { send_unary(&srv, params).await }
    });
    notified_within(&stub.started, "the unwatched turn never started").await;
    assert_eq!(
        board.snapshot(unwatched.execution_id.as_str())[0].work_cutoff_ms,
        Some(bridge_core::execution_policy::DEFAULT_WORK_CUTOFF_MS)
    );
    stub.release.notify_one();
    request.await.unwrap();
    assert!(!stub.requests()[1].client_watching);
}

/// I3: the same over a real socket. Closing the client's TCP connection mid-turn makes the
/// HTTP server drop the unary handler, and with it the watched turn's stream.
#[tokio::test]
async fn a_watched_unary_turn_ends_when_its_client_socket_closes() {
    use tokio::io::AsyncWriteExt;
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let srv = liveness_server(stub.clone(), board.clone(), Arc::new(AlwaysGrant));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, srv.router()).await });

    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": methods::SEND_MESSAGE,
        "params": liveness_unary_msg(&identity, json!({ "a2a-bridge.client_watching": "true" })),
    }))
    .unwrap();
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
            "POST / HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\n{SVC_PARAM_VERSION}: 1.0\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(&body).await.unwrap();
    notified_within(&stub.started, "the unary turn never started").await;
    assert_eq!(board.snapshot(identity.execution_id.as_str()).len(), 1);

    drop(socket);
    notified_within(&stub.cancelled, "closing the socket did not end the turn").await;
    assert!(board.snapshot(identity.execution_id.as_str()).is_empty());
    assert!(stub.requests()[0].client_watching);
}

/// I3: the liveness metadata parses (`"off"` → Off, seconds → Ms) onto the staged turn, an
/// invalid value is `InvalidRequest` before any prompt, and a streaming turn ignores
/// `client_watching` (only unary `message/send` dies with its client).
#[tokio::test]
async fn liveness_metadata_reaches_the_turn_and_invalid_values_are_refused() {
    use bridge_core::turn_liveness::TurnLivenessValueV1;
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let srv = liveness_server(stub.clone(), board.clone(), Arc::new(AlwaysGrant));

    let refused = send_unary(
        &srv,
        liveness_unary_msg(
            &bridge_core::ids::AttemptIdentity::initial().unwrap(),
            json!({ "a2a-bridge.silence_cutoff_secs": "abc" }),
        ),
    )
    .await;
    assert_eq!(
        refused["error"]["code"], JSONRPC_INVALID_REQUEST,
        "{refused}"
    );
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("a2a-bridge.silence_cutoff_secs"));
    assert!(stub.requests().is_empty(), "refused before any prompt");

    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    stub.release.notify_one();
    let completed = send_unary(
        &srv,
        liveness_unary_msg(
            &identity,
            json!({
                "a2a-bridge.silence_cutoff_secs": "off",
                "a2a-bridge.work_cutoff_secs": "600",
            }),
        ),
    )
    .await;
    assert_eq!(completed["result"]["task"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(
        stub.requests().last().cloned().unwrap(),
        TurnLivenessRequestV1 {
            silence: TurnLivenessValueV1::Off,
            work_cutoff: TurnLivenessValueV1::Ms(600_000),
            client_watching: false,
            observer_key: Some(identity.execution_id.as_str().to_owned()),
        }
    );

    let streamed = bridge_core::ids::AttemptIdentity::initial().unwrap();
    stub.release.notify_one();
    let response = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            liveness_unary_msg(&streamed, json!({ "a2a-bridge.client_watching": "true" })),
            "1.0",
        ))
        .await
        .unwrap();
    let _ = body_string(response).await;
    let request = stub.requests().last().cloned().unwrap();
    assert!(
        !request.client_watching,
        "streaming ignores client_watching"
    );
    assert_eq!(
        request.observer_key.as_deref(),
        Some(streamed.execution_id.as_str())
    );
}

/// I3: a served workflow's node turns are found by `TaskLiveness` under the served task
/// id, and the request's `client_watching` and cutoff metadata are ignored: the node turns
/// run under the workflow's own policy, its run-wide cutoff remaining the backstop.
#[tokio::test]
async fn served_workflow_turns_are_found_under_the_task_id_and_ignore_client_watching() {
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let registry = FakeRegistry::single("kiro", stub.clone());
    let executor = Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
        registry.clone() as Arc<dyn AgentRegistry>,
    ));
    let graph = Arc::new(bridge_workflow::graph::WorkflowGraph {
        id: bridge_core::ids::WorkflowId::parse("code-review").unwrap(),
        nodes: vec![WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: bridge_core::ids::NodeId::parse("only").unwrap(),
            agent: AgentId::parse("kiro").unwrap(),
            prompt_template: "review {{input}}".into(),
            inputs: vec![],
            retry: None,
            harvest_sanitization: None,
        }],
        panel: None,
        controls: None,
    });
    let srv = Arc::new(
        InboundServer::from_coordinator(
            test_coordinator_over_in_memory_history(
                registry as Arc<dyn AgentRegistry>,
                Arc::new(FakeStore::default()),
                Arc::new(AutoApprove),
                Some(executor),
                HashMap::from([(graph.id.clone(), graph)]),
                Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
                None,
                None,
                None,
            ),
            Arc::new(WorkflowOnlyRoute),
            Arc::new(AlwaysGrant),
            "http://localhost:8080",
            Arc::new(NoDelegation),
            "kiro",
        )
        .with_liveness_board(board.clone()),
    );
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let mut params = liveness_unary_msg(
        &identity,
        json!({
            "a2a-bridge.skill": "code-review",
            "a2a-bridge.client_watching": "true",
            "a2a-bridge.silence_cutoff_secs": "600",
            "a2a-bridge.work_cutoff_secs": "60",
        }),
    );
    params["message"]["text"] = json!(typed_code_review_input());

    let submitted = send_unary(&srv, params).await;
    let task = submitted["result"]["locator"]["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("a detached workflow locator: {submitted}"))
        .to_owned();
    notified_within(&stub.started, "the workflow node never started").await;

    let (status, live) = task_liveness_response(srv.clone(), &task).await;
    assert_eq!(status, StatusCode::OK, "{live}");
    assert_eq!(live["result"]["turns"].as_array().unwrap().len(), 1);
    let staged = stub.requests();
    assert_eq!(
        staged,
        vec![TurnLivenessRequestV1 {
            silence: bridge_core::turn_liveness::TurnLivenessValueV1::Off,
            work_cutoff: bridge_core::turn_liveness::TurnLivenessValueV1::Off,
            client_watching: false,
            observer_key: Some(task.clone()),
        }],
        "the node turn runs under the workflow's policy, never the request's knobs"
    );

    stub.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !board.snapshot(&task).is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the node turn leaves the board");
}

/// I3 review round 2: the wire contract is strings only. A native JSON number (zero
/// included) or boolean for any of the three keys is `InvalidRequest` on `message/send` and
/// `message/stream` alike, before any prompt.
#[tokio::test]
async fn non_string_liveness_metadata_is_refused_at_the_server_before_any_prompt() {
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let srv = liveness_server(stub.clone(), board, Arc::new(AlwaysGrant));
    for (key, value) in [
        ("a2a-bridge.work_cutoff_secs", json!(0)),
        ("a2a-bridge.work_cutoff_secs", json!(600)),
        ("a2a-bridge.silence_cutoff_secs", json!(0)),
        ("a2a-bridge.silence_cutoff_secs", json!(600)),
        ("a2a-bridge.client_watching", json!(true)),
        ("a2a-bridge.client_watching", json!(false)),
    ] {
        for method in [methods::SEND_MESSAGE, methods::SEND_STREAMING_MESSAGE] {
            // An accepted request reaches the stub, which parks: bounded, it fails instead.
            let body = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let response = router(srv.clone())
                    .oneshot(post_request(
                        method,
                        liveness_unary_msg(
                            &bridge_core::ids::AttemptIdentity::initial().unwrap(),
                            json!({ key: value }),
                        ),
                        "1.0",
                    ))
                    .await
                    .unwrap();
                body_string(response).await
            })
            .await
            .unwrap_or_else(|_| panic!("{method} {key}={value} was dispatched, not refused"));
            let refused: Value = serde_json::from_str(&body)
                .unwrap_or_else(|e| panic!("{method} {key}={value}: {e}: {body}"));
            assert_eq!(
                refused["error"]["code"], JSONRPC_INVALID_REQUEST,
                "{method} {key}={value}: {refused}"
            );
            assert!(
                refused["error"]["message"].as_str().unwrap().contains(key),
                "{method} {key}={value}: {refused}"
            );
        }
    }
    assert!(stub.requests().is_empty(), "refused before any prompt");
}

/// A fan-out server whose local leg is `backend`, sharing `board` with `TaskLiveness`.
fn liveness_fanout_server(
    backend: Arc<dyn AgentBackend>,
    board: Arc<TurnLivenessBoard>,
) -> Arc<InboundServer> {
    let coord = test_coordinator(
        FakeRegistry::single("kiro", backend),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
    );
    Arc::new(
        InboundServer::from_coordinator(
            coord,
            Arc::new(FanoutSkillRoute),
            Arc::new(AlwaysGrant),
            "http://localhost:8080",
            FakeDelegation::new(vec![Ok(Event::artifact("PA"))], Some("p1")),
            "kiro",
        )
        .with_liveness_board(board),
    )
}

fn liveness_fanout_msg(identity: &bridge_core::ids::AttemptIdentity, extra: Value) -> Value {
    let mut params = liveness_unary_msg(identity, extra);
    params["message"]["metadata"]["a2a-bridge.skill"] = json!("fan-out");
    params
}

/// I3 review round 2: a unary fan-out's local leg runs under the request's cutoffs and is
/// registered under the served task id while it is held open, then leaves the board when it
/// completes. Before, the leg ran with the defaults and `TaskLiveness` found nothing.
#[tokio::test]
async fn a_unary_fanout_local_leg_carries_the_request_liveness_until_it_completes() {
    use bridge_core::turn_liveness::TurnLivenessValueV1;
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let srv = liveness_fanout_server(stub.clone(), board.clone());
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = identity.execution_id.as_str().to_owned();

    let request = tokio::spawn({
        let srv = srv.clone();
        let params = liveness_fanout_msg(
            &identity,
            json!({
                "a2a-bridge.silence_cutoff_secs": "off",
                "a2a-bridge.work_cutoff_secs": "60",
            }),
        );
        async move { send_unary(&srv, params).await }
    });
    notified_within(&stub.started, "the fan-out local leg never started").await;

    let (status, live) = task_liveness_response(srv.clone(), &task).await;
    assert_eq!(status, StatusCode::OK, "{live}");
    let turns: Vec<bridge_core::turn_liveness::TurnLivenessSnapshotV1> =
        serde_json::from_value(live["result"]["turns"].clone()).unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].work_cutoff_ms, Some(60_000));
    assert_eq!(turns[0].silence_cutoff_ms, None);
    assert_eq!(
        stub.requests(),
        vec![TurnLivenessRequestV1 {
            silence: TurnLivenessValueV1::Off,
            work_cutoff: TurnLivenessValueV1::Ms(60_000),
            client_watching: false,
            observer_key: Some(task.clone()),
        }]
    );

    stub.release.notify_one();
    let response = request.await.unwrap();
    assert_eq!(
        response["result"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{response}"
    );
    let (_, after) = task_liveness_response(srv, &task).await;
    assert_eq!(after["error"]["message"], "task not found");
}

/// I3 review round 2: a unary fan-out sent with `client_watching=true` stages its local leg
/// watched (no default work cutoff), and dropping the request (the client disconnects)
/// drops that leg's stream, which is what cancels the ACP prompt (`session/cancel`); the leg
/// leaves the board.
#[tokio::test]
async fn a_watched_unary_fanout_local_leg_dies_with_its_client() {
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let srv = liveness_fanout_server(stub.clone(), board.clone());
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = identity.execution_id.as_str().to_owned();

    let mut request = Box::pin(router(srv).oneshot(post_request(
        methods::SEND_MESSAGE,
        liveness_fanout_msg(&identity, json!({ "a2a-bridge.client_watching": "true" })),
        "1.0",
    )));
    tokio::select! {
        _ = &mut request => panic!("a parked fan-out leg must not answer"),
        _ = stub.started.notified() => {}
    }
    let turns = board.snapshot(&task);
    assert_eq!(turns.len(), 1, "the leg is registered under the task id");
    assert_eq!(
        turns[0].work_cutoff_ms, None,
        "a watched leg has no default work cutoff"
    );

    drop(request);
    notified_within(
        &stub.cancelled,
        "the disconnect did not end the fan-out leg",
    )
    .await;
    assert!(board.snapshot(&task).is_empty());
    assert_eq!(
        stub.requests(),
        vec![TurnLivenessRequestV1 {
            client_watching: true,
            observer_key: Some(task),
            ..TurnLivenessRequestV1::default()
        }]
    );
}

/// I3 review round 2: a streaming fan-out's local leg takes the request's cutoffs and the
/// task id as its observer key but ignores `client_watching` (it keeps the default 2 h work
/// cutoff), and leaves the board when the caller disconnects.
#[tokio::test]
async fn a_streaming_fanout_local_leg_ignores_client_watching_and_leaves_on_disconnect() {
    use bridge_core::turn_liveness::TurnLivenessValueV1;
    let board = Arc::new(TurnLivenessBoard::default());
    let stub = HeartbeatStubBackend::new(board.clone());
    let srv = liveness_fanout_server(stub.clone(), board.clone());
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = identity.execution_id.as_str().to_owned();

    let response = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            liveness_fanout_msg(
                &identity,
                json!({
                    "a2a-bridge.client_watching": "true",
                    "a2a-bridge.silence_cutoff_secs": "600",
                }),
            ),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    notified_within(&stub.started, "the fan-out local leg never started").await;

    let (status, live) = task_liveness_response(srv, &task).await;
    assert_eq!(status, StatusCode::OK, "{live}");
    let turns: Vec<bridge_core::turn_liveness::TurnLivenessSnapshotV1> =
        serde_json::from_value(live["result"]["turns"].clone()).unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].silence_cutoff_ms, Some(600_000));
    assert_eq!(
        turns[0].work_cutoff_ms,
        Some(bridge_core::execution_policy::DEFAULT_WORK_CUTOFF_MS),
        "streaming ignores client_watching"
    );
    assert_eq!(
        stub.requests(),
        vec![TurnLivenessRequestV1 {
            silence: TurnLivenessValueV1::Ms(600_000),
            observer_key: Some(task.clone()),
            ..TurnLivenessRequestV1::default()
        }]
    );

    drop(response);
    notified_within(
        &stub.cancelled,
        "the disconnect did not end the fan-out leg",
    )
    .await;
    assert!(board.snapshot(&task).is_empty());
}

fn warm_msg(text: &str) -> serde_json::Value {
    json!({ "message": { "contextId": "c1", "text": text, "metadata": { "a2a-bridge.agent": "a" } } })
}

#[tokio::test]
async fn seed_prepended_unary() {
    let (srv, sm, backend) = seed_test_server();
    let ctx = ContextId::parse("c1").unwrap();
    let r = router(srv.clone())
        .oneshot(post_request(methods::SEND_MESSAGE, warm_msg("go"), "1.0"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    wait_idle(&sm, &ctx).await;
    sm.compact_session(&ctx, |_b, _s| async { Ok("S".to_string()) })
        .await
        .unwrap();
    backend.clear_prompted_parts(); // drop the warm-up turn; only the seeded turn remains
    let r = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            warm_msg("hello"),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    let parts = backend.prompted_parts();
    let turn = parts.last().expect("a seeded turn was prompted");
    assert_eq!(turn[0], "[Summary of earlier context in this session]\nS");
    assert_eq!(turn[1], "hello");
}

#[tokio::test]
async fn seed_prepended_streaming() {
    let (srv, sm, backend) = seed_test_server();
    let ctx = ContextId::parse("c1").unwrap();
    let r = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            warm_msg("go"),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = collect_sse_frames(r).await;
    wait_idle(&sm, &ctx).await;
    sm.compact_session(&ctx, |_b, _s| async { Ok("S".to_string()) })
        .await
        .unwrap();
    backend.clear_prompted_parts();
    let r = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            warm_msg("hello"),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = collect_sse_frames(r).await;
    let parts = backend.prompted_parts();
    let turn = parts.last().expect("a seeded turn was prompted");
    assert_eq!(turn[0], "[Summary of earlier context in this session]\nS");
    assert_eq!(turn[1], "hello");
}

#[tokio::test]
async fn session_compact_dispatch() {
    let (srv, sm, _backend) = seed_test_server();
    let ctx = ContextId::parse("c1").unwrap();
    let r = router(srv.clone())
        .oneshot(post_request(methods::SEND_MESSAGE, warm_msg("go"), "1.0"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    wait_idle(&sm, &ctx).await;
    // The handler's summarize_collect drives WarmRecordingBackend::prompt -> "warm" (non-empty) -> compacts.
    let r = router(srv)
        .oneshot(post_request(
            "SessionCompact",
            json!({ "contextId": "c1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let v: Value = serde_json::from_str(&body_string(r).await).unwrap();
    assert_eq!(
        v["result"],
        json!({ "contextId": "c1", "compacted": true, "generation": 1 })
    );
}

#[tokio::test]
async fn session_compact_unknown_ctx_is_not_found() {
    let (srv, _sm, _backend) = seed_test_server();
    let r = router(srv)
        .oneshot(post_request(
            "SessionCompact",
            json!({ "contextId": "nope" }),
            "1.0",
        ))
        .await
        .unwrap();
    // SessionNotFound is RejectRequest -> HTTP 400 (matches session_clear_unknown_ctx_is_not_found :6617-6621).
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let v: Value = serde_json::from_str(&body_string(r).await).unwrap();
    assert_eq!(v["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert_eq!(v["error"]["message"], "session not found");
}

struct UsageThenTextBackend;

#[async_trait::async_trait]
impl AgentBackend for UsageThenTextBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let updates = vec![
            Ok(Update::Usage(UsageSnapshot {
                used: Some(123),
                size: Some(1000),
                cost: None,
                terminal: None,
                at_ms: 0,
            })),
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

struct NoUsageIdleBackend;

#[async_trait::async_trait]
impl AgentBackend for NoUsageIdleBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        Ok(Box::pin(futures::stream::pending::<
            Result<Update, BridgeError>,
        >()))
    }

    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

struct UsageThenIdleBackend;

#[async_trait::async_trait]
impl AgentBackend for UsageThenIdleBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        let usage = Ok(Update::Usage(UsageSnapshot {
            used: Some(123),
            size: Some(1000),
            cost: None,
            terminal: None,
            at_ms: 0,
        }));
        Ok(Box::pin(async_stream::stream! {
            yield usage;
            futures::future::pending::<()>().await;
        }))
    }

    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

/// A route that honors `meta.agent` (resolving to `Local(agent)`), falling back
/// to the registry default — mirrors the real binary `SkillRoute` for the local
/// arm so the registry-resolution path is exercised by agent id.
struct RegistryRoute {
    default: AgentId,
}
impl RouteDecision for RegistryRoute {
    fn route_before_default(&self, t: &TaskMeta) -> Result<Option<RouteTarget>, BridgeError> {
        Ok(t.agent.clone().map(RouteTarget::Local))
    }

    fn route(&self, t: &TaskMeta) -> Result<RouteTarget, BridgeError> {
        Ok(RouteTarget::Local(
            t.agent.clone().unwrap_or_else(|| self.default.clone()),
        ))
    }
}

/// An `AgentEntry` with a model default (used to prove base config flows).
fn entry_with_model(id: &str, model: &str) -> AgentEntry {
    let mut e = bare_entry(id);
    e.model = Some(model.into());
    e
}

/// Build a server over an explicit registry + `RegistryRoute(default)`.
fn build_registry(registry: Arc<dyn AgentRegistry>, default: &str) -> Arc<InboundServer> {
    let coord = test_coordinator(
        registry,
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
    );
    Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(RegistryRoute {
            default: AgentId::parse(default).unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ))
}

/// A unary SendMessage selecting `agent`, with optional model override.
fn agent_params(agent: &str, model: Option<&str>) -> Value {
    let mut md = json!({ "a2a-bridge.agent": agent });
    if let Some(m) = model {
        md["a2a-bridge.model"] = json!(m);
    }
    json!({ "message": { "text": "go", "metadata": md } })
}

#[tokio::test]
async fn local_dispatch_routes_by_agent_id() {
    // Registry has "a" and "b"; a request selecting agent="b" must drive the
    // "b" backend (its artifact text is "b"), NOT the "a"/default backend.
    let (a, _a_cfg) = RecordingBackend::new("a");
    let (b, _b_cfg) = RecordingBackend::new("b");
    let a_prompted = a.clone();
    let b_prompted = b.clone();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![
            (bare_entry("a"), a as Arc<dyn AgentBackend>),
            (bare_entry("b"), b as Arc<dyn AgentBackend>),
        ],
    );
    let srv = build_registry(registry, "a");

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            agent_params("b", None),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["result"]["artifact"]["text"], "b",
        "agent=b must drive the b backend: {body}"
    );
    assert!(
        b_prompted.prompted.load(Ordering::SeqCst),
        "the b backend must be prompted"
    );
    assert!(
        !a_prompted.prompted.load(Ordering::SeqCst),
        "the a/default backend must NOT be prompted"
    );
}

#[tokio::test]
async fn unknown_agent_returns_clear_error() {
    // agent="zzz" is absent → a JSON-RPC error mentioning the unknown agent,
    // never a panic.
    let (a, _) = RecordingBackend::new("a");
    let registry =
        FakeRegistry::with_entries("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
    let srv = build_registry(registry, "a");

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            agent_params("zzz", None),
            "1.0",
        ))
        .await
        .unwrap();
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(
        v.get("error").is_some(),
        "expected a JSON-RPC error: {body}"
    );
    let msg = v["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("unknown agent") && msg.contains("zzz"),
        "error must name the unknown agent: {body}"
    );
}

#[tokio::test]
async fn unknown_agent_streaming_yields_failed_terminal_not_panic() {
    // Streaming counterpart: an unknown agent must produce a terminal Failed
    // SSE frame, never a panic.
    let (a, _) = RecordingBackend::new("a");
    let registry =
        FakeRegistry::with_entries("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
    let srv = build_registry(registry, "a");

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            agent_params("zzz", None),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(
        body.contains("unknown agent"),
        "SSE error frame must mention the unknown agent: {body}"
    );
    let payloads = sse_data_payloads(&body);
    let last: a2a::StreamResponse = serde_json::from_str(payloads.last().unwrap()).unwrap();
    assert!(
        matches!(
            &last,
            a2a::StreamResponse::StatusUpdate(e) if e.status.state == a2a::TaskState::Failed
        ),
        "final frame must be terminal statusUpdate(Failed): {}",
        payloads.last().unwrap()
    );
}

#[tokio::test]
async fn override_applies_via_configure_session() {
    // agent="a" + model override → the a backend's configure_session receives
    // EffectiveConfig{ model: "override-m", .. }.
    let (a, a_cfg) = RecordingBackend::new("a");
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(entry_with_model("a", "base-m"), a as Arc<dyn AgentBackend>)],
    );
    let srv = build_registry(registry, "a");

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            agent_params("a", Some("override-m")),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;

    let spec = a_cfg
        .lock()
        .unwrap()
        .clone()
        .expect("configure_session ran");
    assert_eq!(
        spec.config.model.as_deref(),
        Some("override-m"),
        "the per-request model override must reach configure_session"
    );
}

#[tokio::test]
async fn base_config_applied_with_no_override() {
    // agent="a" (entry "a" has model="base-m"), NO override → configure_session
    // receives the entry's base model.
    let (a, a_cfg) = RecordingBackend::new("a");
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(entry_with_model("a", "base-m"), a as Arc<dyn AgentBackend>)],
    );
    let srv = build_registry(registry, "a");

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            agent_params("a", None),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;

    let spec = a_cfg
        .lock()
        .unwrap()
        .clone()
        .expect("configure_session ran");
    assert_eq!(
        spec.config.model.as_deref(),
        Some("base-m"),
        "the entry's base model must flow even with no override"
    );
}

// ---- Task 11: binding-driven follow-up/cancel + RAII eviction ----

/// Build a server over an explicit registry + `RegistryRoute(default)`, sharing
/// the given store so a test can inspect persisted task/session state.
fn build_registry_store(
    registry: Arc<dyn AgentRegistry>,
    store: Arc<dyn SessionStore>,
    default: &str,
) -> Arc<InboundServer> {
    let coord = test_coordinator(registry, store, Arc::new(AutoApprove));
    Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(RegistryRoute {
            default: AgentId::parse(default).unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ))
}

#[tokio::test]
async fn warm_continue_reuses_session_no_binding_guard() {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(
            sm.clone(),
            registry_for_srv,
            store.clone(),
            Arc::new(AutoApprove),
            None,
        ),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));

    let ctx = ContextId::parse("c1").unwrap();
    let params = || {
        json!({
            "message": {
                "contextId": "c1",
                "text": "go",
                "metadata": { "a2a-bridge.agent": "a" }
            }
        })
    };

    let resp1 = router(srv.clone())
        .oneshot(post_request(methods::SEND_MESSAGE, params(), "1.0"))
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let _ = body_string(resp1).await;
    for _ in 0..50 {
        if matches!(
            sm.status(&ctx).await.as_ref().map(|s| s.state),
            Some("idle")
        ) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(matches!(
        sm.status(&ctx).await.as_ref().map(|s| s.state),
        Some("idle")
    ));
    assert!(
        backend.forgotten.lock().unwrap().is_empty(),
        "warm dispatch must not install/drop a BindingGuard between turns"
    );

    let resp2 = router(srv.clone())
        .oneshot(post_request(methods::SEND_MESSAGE, params(), "1.0"))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let _ = body_string(resp2).await;
    for _ in 0..50 {
        if matches!(
            sm.status(&ctx).await.as_ref().map(|s| s.state),
            Some("idle")
        ) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    assert_eq!(
        *backend.sessions.lock().unwrap(),
        vec!["ctx-c1-g0".to_string(), "ctx-c1-g0".to_string()]
    );
    assert!(
        backend.forgotten.lock().unwrap().is_empty(),
        "warm turns finish through WarmTurnGuard, not BindingGuard::forget_session"
    );
    let task = TaskId::parse("task-1").unwrap();
    assert_eq!(
        store
            .session_for(&task)
            .await
            .unwrap()
            .expect("task session stored")
            .as_str(),
        "ctx-c1-g0"
    );
}

#[tokio::test]
async fn warm_streaming_records_usage_without_emitting_usage_frame() {
    let backend: Arc<dyn AgentBackend> = Arc::new(UsageThenTextBackend);
    let registry = FakeRegistry::with_entries("a", vec![(bare_entry("a"), backend)]);
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(
            sm.clone(),
            registry_for_srv,
            store,
            Arc::new(AutoApprove),
            None,
        ),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    let ctx = ContextId::parse("c1").unwrap();

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({
                "message": {
                    "contextId": "c1",
                    "text": "go",
                    "metadata": { "a2a-bridge.agent": "a" }
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;

    let mut usage = None;
    for _ in 0..50 {
        usage = sm.status(&ctx).await.map(|s| s.usage);
        if usage.as_ref().and_then(|u| u.used) == Some(123) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let usage = usage.expect("warm handle should still exist after turn");
    assert_eq!(usage.used, Some(123));
    assert_eq!(usage.size, Some(1000));

    let payloads = sse_data_payloads(&body);
    // The normal Slice-1 frame sequence is UNCHANGED (DoD-5): the translator's Status flush
    // ("ok") + the final Artifact ("ok") + the terminal Completed. Usage adds NO frame.
    assert_eq!(
        payloads.len(),
        3,
        "usage telemetry must not add an SSE frame: {body}"
    );
    assert!(
        payloads
            .iter()
            .all(|payload| !payload.contains("\"usage\"")),
        "usage telemetry must not be present on the wire: {body}"
    );
    // The artifact frame carries the agent text; usage never appears as its own frame.
    let artifact = payloads
        .iter()
        .find_map(
            |p| match serde_json::from_str::<a2a::StreamResponse>(p).unwrap() {
                a2a::StreamResponse::ArtifactUpdate(e) => Some(e),
                _ => None,
            },
        )
        .expect("an artifact frame must be present");
    let data = serde_json::to_value(&artifact.artifact).unwrap();
    assert_eq!(data["parts"][0]["text"], "ok");
    let terminal: a2a::StreamResponse = serde_json::from_str(payloads.last().unwrap()).unwrap();
    assert!(
        matches!(
            terminal,
            a2a::StreamResponse::StatusUpdate(e)
                if e.status.state == a2a::TaskState::Completed
        ),
        "last payload must be terminal Completed: {}",
        payloads.last().unwrap()
    );
}

#[tokio::test]
async fn warm_unary_records_usage_without_emitting_usage_on_wire() {
    // The unary (collect) recording path: a warm SEND_MESSAGE turn whose backend emits
    // Update::Usage records it on the handle, the artifact is the agent text, and usage
    // never appears in the unary response (DoD-5).
    let backend: Arc<dyn AgentBackend> = Arc::new(UsageThenTextBackend);
    let registry = FakeRegistry::with_entries("a", vec![(bare_entry("a"), backend)]);
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(
            sm.clone(),
            registry_for_srv,
            store,
            Arc::new(AutoApprove),
            None,
        ),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    let ctx = ContextId::parse("c-unary").unwrap();

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({
                "message": {
                    "contextId": "c-unary",
                    "text": "go",
                    "metadata": { "a2a-bridge.agent": "a" }
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["result"]["artifact"]["text"], "ok",
        "unary artifact must be the agent text, usage excluded: {body}"
    );
    assert!(
        !body.contains("\"usage\""),
        "usage telemetry must not be present on the unary wire: {body}"
    );
    // The unary loop records usage synchronously before the response is built.
    let usage = sm
        .status(&ctx)
        .await
        .expect("warm handle should still exist after the turn")
        .usage;
    assert_eq!(usage.used, Some(123));
    assert_eq!(usage.size, Some(1000));
}

#[tokio::test]
async fn session_status_release_cancel_dispatch() {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(
            sm.clone(),
            registry_for_srv,
            store,
            Arc::new(AutoApprove),
            None,
        ),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    let ctx = ContextId::parse("c1").unwrap();
    let warm_params = json!({
        "message": {
            "contextId": "c1",
            "text": "go",
            "metadata": { "a2a-bridge.agent": "a" }
        }
    });

    let resp = router(srv.clone())
        .oneshot(post_request(methods::SEND_MESSAGE, warm_params, "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;
    for _ in 0..50 {
        if matches!(
            sm.status(&ctx).await.as_ref().map(|s| s.state),
            Some("idle")
        ) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let resp = router(srv.clone())
        .oneshot(post_request(
            "SessionStatus",
            json!({ "contextId": "c1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["contextId"], "c1");
    assert_eq!(v["result"]["state"], "idle");
    assert_eq!(v["result"]["agent"], "a");
    assert_eq!(v["result"]["generation"], 0);
    assert!(v["result"]["idleAgeMs"].is_number());
    assert_eq!(
        v["result"]["capabilities"],
        json!({
            "loadSession": false,
            "resume": false,
            "close": false,
            "list": false,
            "delete": false,
        })
    );
    assert_eq!(v["result"]["usage"]["used"], 14584);
    assert_eq!(v["result"]["usage"]["size"], 258400);
    let wf = v["result"]["usage"]["windowFraction"].as_f64().unwrap();
    assert!((wf - 0.0564).abs() < 1e-3, "windowFraction was {wf}");
    assert!(v["result"]["usage"]["atMs"].as_u64().unwrap() > 0);
    assert!(v["result"]["usage"]["cost"].is_null());

    let resp = router(srv.clone())
        .oneshot(post_request(
            "SessionCancel",
            json!({ "contextId": "c1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["contextId"], "c1");
    assert_eq!(v["result"]["canceled"], true);

    let resp = router(srv.clone())
        .oneshot(post_request(
            "SessionStatus",
            json!({ "contextId": "c1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["state"], "idle");

    let resp = router(srv.clone())
        .oneshot(post_request(
            "SessionRelease",
            json!({ "contextId": "c1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["contextId"], "c1");
    assert_eq!(v["result"]["released"], true);

    let resp = router(srv)
        .oneshot(post_request(
            "SessionStatus",
            json!({ "contextId": "c1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert_eq!(v["error"]["message"], "session not found");
}

#[tokio::test]
async fn session_status_lists_pending_permissions() {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let perm_registry = bridge_core::permission::PermissionRegistry::new();
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(
            sm.clone(),
            registry_for_srv,
            store,
            Arc::new(AutoApprove),
            Some(Arc::clone(&perm_registry)),
        ),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));

    let ctx = ContextId::parse("c-perm").unwrap();
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({
                "message": {
                    "contextId": "c-perm",
                    "text": "go",
                    "metadata": { "a2a-bridge.agent": "a" }
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;
    assert!(
        sm.status(&ctx).await.is_some(),
        "pending permission visibility requires a live warm handle"
    );

    let op = OperationId::parse("turn-1").unwrap();
    let key = bridge_core::permission::PermKey {
        context_id: ctx.clone(),
        generation: 0,
        op: op.clone(),
        request_id: "r1".into(),
    };
    let (_rx, _guard) = perm_registry.register(
        key,
        bridge_core::permission::PendingPermissionView {
            request_id: "r1".into(),
            tool_call_id: "tool-1".into(),
            generation: 0,
            op,
            title: "write /tmp/x".into(),
            options: vec![bridge_core::permission::PermissionOptionView {
                option_id: "approved".into(),
                name: "Yes, proceed".into(),
                kind: "allow_once".into(),
            }],
            raw_input: Some(r#"{"command":["touch","/tmp/x"]}"#.into()),
            timeout_ms: 120_000,
        },
    );

    let resp = router(srv)
        .oneshot(post_request(
            "SessionStatus",
            json!({ "contextId": "c-perm" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    let pending = v["result"]["pendingPermissions"].as_array().unwrap();
    assert_eq!(pending.len(), 1, "body: {body}");
    assert_eq!(pending[0]["requestId"], "r1");
    assert_eq!(pending[0]["toolCallId"], "tool-1");
    assert_eq!(pending[0]["title"], "write /tmp/x");
    assert_eq!(pending[0]["options"][0]["optionId"], "approved");
    assert_eq!(pending[0]["options"][0]["name"], "Yes, proceed");
    assert_eq!(pending[0]["rawInput"], r#"{"command":["touch","/tmp/x"]}"#);
    assert_eq!(pending[0]["timeoutMs"], 120_000);
}

#[tokio::test]
async fn session_status_pending_permissions_empty_without_registry() {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(sm, registry_for_srv, store, Arc::new(AutoApprove), None),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));

    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({
                "message": {
                    "contextId": "c-no-reg",
                    "text": "go",
                    "metadata": { "a2a-bridge.agent": "a" }
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;

    let resp = router(srv)
        .oneshot(post_request(
            "SessionStatus",
            json!({ "contextId": "c-no-reg" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["pendingPermissions"], json!([]));
}

fn warm_server_with_permission_registry() -> (
    Arc<InboundServer>,
    Arc<crate::session_manager::SessionManager>,
    Arc<bridge_core::permission::PermissionRegistry>,
) {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let perm_registry = bridge_core::permission::PermissionRegistry::new();
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(
            sm.clone(),
            registry_for_srv,
            store,
            Arc::new(AutoApprove),
            Some(Arc::clone(&perm_registry)),
        ),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    (srv, sm, perm_registry)
}

fn register_pending_permission(
    reg: &Arc<bridge_core::permission::PermissionRegistry>,
    ctx: &str,
    request_id: &str,
) -> (
    tokio::sync::oneshot::Receiver<bridge_core::permission::PermissionResolution>,
    bridge_core::permission::PermitGuard,
) {
    let op = OperationId::parse("turn-1").unwrap();
    reg.register(
        bridge_core::permission::PermKey {
            context_id: ContextId::parse(ctx).unwrap(),
            generation: 1,
            op: op.clone(),
            request_id: request_id.into(),
        },
        bridge_core::permission::PendingPermissionView {
            request_id: request_id.into(),
            tool_call_id: "tool-1".into(),
            generation: 1,
            op,
            title: "write file".into(),
            options: Vec::new(),
            raw_input: None,
            timeout_ms: 120_000,
        },
    )
}

#[tokio::test]
async fn session_inject_queues() {
    let (srv, sm, _perm_registry) = warm_server_with_permission_registry();
    let ctx = ContextId::parse("c-inject").unwrap();
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            json!({
                "message": {
                    "contextId": "c-inject",
                    "text": "go",
                    "metadata": { "a2a-bridge.agent": "a" }
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;

    let resp = router(srv)
        .oneshot(post_request(
            "SessionInject",
            json!({ "contextId": "c-inject", "text": "queued" }),
            "1.0",
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["contextId"], "c-inject");
    assert_eq!(v["result"]["queued"], 1);
    assert_eq!(sm.pending_inject_count(&ctx).await, 1);
}

#[tokio::test]
async fn session_permit_resolves() {
    let (srv, _sm, perm_registry) = warm_server_with_permission_registry();
    let (rx, _guard) = register_pending_permission(&perm_registry, "c-permit-ok", "req-ok");

    let resp = router(srv)
        .oneshot(post_request(
            "SessionPermit",
            json!({
                "contextId": "c-permit-ok",
                "generation": 1,
                "op": "turn-1",
                "requestId": "req-ok",
                "decision": { "decision": "approve", "optionId": "approved" }
            }),
            "1.0",
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["resolved"], true);
    match rx.await.unwrap() {
        bridge_core::permission::PermissionResolution::Decided(
            bridge_core::domain::PermitDecision::Approve { option_id },
        ) => assert_eq!(option_id.as_deref(), Some("approved")),
        other => panic!("unexpected permission resolution: {other:?}"),
    }
}

#[tokio::test]
async fn session_permit_escalate_no_resolve() {
    let (srv, _sm, perm_registry) = warm_server_with_permission_registry();
    let ctx = ContextId::parse("c-permit-escalate").unwrap();
    let (mut rx, _guard) =
        register_pending_permission(&perm_registry, "c-permit-escalate", "req-escalate");

    let resp = router(srv)
        .oneshot(post_request(
            "SessionPermit",
            json!({
                "contextId": "c-permit-escalate",
                "generation": 1,
                "op": "turn-1",
                "requestId": "req-escalate",
                "decision": { "decision": "escalate", "reason": "ask human" }
            }),
            "1.0",
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["resolved"], false);
    assert_eq!(perm_registry.pending(&ctx).len(), 1);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn session_clear_dispatch() {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(
            sm.clone(),
            registry_for_srv,
            store,
            Arc::new(AutoApprove),
            None,
        ),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));
    let ctx = ContextId::parse("c1").unwrap();
    let warm_params = json!({
        "message": {
            "contextId": "c1",
            "text": "go",
            "metadata": { "a2a-bridge.agent": "a" }
        }
    });

    let resp = router(srv.clone())
        .oneshot(post_request(methods::SEND_MESSAGE, warm_params, "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;
    for _ in 0..50 {
        if matches!(
            sm.status(&ctx).await.as_ref().map(|s| s.state),
            Some("idle")
        ) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let resp = router(srv)
        .oneshot(post_request(
            "SessionClear",
            json!({ "contextId": "c1" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["result"],
        json!({ "contextId": "c1", "cleared": true, "generation": 1 })
    );
}

#[tokio::test]
async fn session_release_workflow_parent_sweeps_children() {
    let (srv, sm, _) = seed_test_server();
    let parent = ContextId::parse("c-workflow").unwrap();
    let child = ContextId::parse("c-workflow::workflow::wf::node::n1").unwrap();
    sm.checkout_child_turn(&parent, &child, AgentId::parse("a").unwrap(), None, None)
        .await
        .expect("child checkout");
    assert!(
        sm.status(&child).await.is_some(),
        "child handle should exist before release"
    );

    let resp = router(srv)
        .oneshot(post_request(
            "SessionRelease",
            json!({ "contextId": "c-workflow" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["result"],
        json!({ "contextId": "c-workflow", "released": true })
    );
    assert!(
        sm.status(&child).await.is_none(),
        "release on the workflow parent must free child handles"
    );
}

#[tokio::test]
async fn session_release_rejects_during_active_workflow_run() {
    let (srv, sm, _) = seed_test_server();
    let ctx = ContextId::parse("c-active-release").unwrap();
    let child = ContextId::parse("c-active-release::workflow::wf::node::n1").unwrap();
    sm.checkout_child_turn(&ctx, &child, AgentId::parse("a").unwrap(), None, None)
        .await
        .expect("child checkout");
    srv.workflow_runs()
        .lock()
        .await
        .insert(ctx.clone(), tokio_util::sync::CancellationToken::new());

    let resp = router(srv)
        .oneshot(post_request(
            "SessionRelease",
            json!({ "contextId": "c-active-release" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert_eq!(v["error"]["message"], "session busy");
    assert!(
        sm.status(&child).await.is_some(),
        "busy release must not sweep an active workflow child"
    );
}

#[tokio::test]
async fn session_release_during_run_start_is_atomic() {
    let (srv, sm, backend) = seed_test_server();
    let parent = ContextId::parse("c-release-atomic").unwrap();
    let child = ContextId::parse("c-release-atomic::workflow::wf::node::n1").unwrap();
    sm.checkout_child_turn(&parent, &child, AgentId::parse("a").unwrap(), None, None)
        .await
        .expect("child checkout");
    let release_gate = backend.gate_release_session();

    let release = tokio::spawn({
        let srv = srv.clone();
        async move {
            router(srv)
                .oneshot(post_request(
                    "SessionRelease",
                    json!({ "contextId": "c-release-atomic" }),
                    "1.0",
                ))
                .await
                .unwrap()
        }
    });

    backend.wait_release_started().await;
    let workflow_runs_locked = srv.workflow_runs().try_lock().is_err();

    release_gate.send(()).unwrap();
    let resp = release.await.unwrap();
    assert!(
        workflow_runs_locked,
        "SessionRelease must hold workflow_runs while sweeping children"
    );
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["result"],
        json!({ "contextId": "c-release-atomic", "released": true })
    );
}

#[tokio::test]
async fn session_clear_rejects_during_active_workflow_run() {
    let (srv, sm, _) = seed_test_server();
    let ctx = ContextId::parse("c-active-clear").unwrap();
    let child = ContextId::parse("c-active-clear::workflow::wf::node::n1").unwrap();
    sm.checkout_child_turn(&ctx, &child, AgentId::parse("a").unwrap(), None, None)
        .await
        .expect("child checkout");
    srv.workflow_runs()
        .lock()
        .await
        .insert(ctx.clone(), tokio_util::sync::CancellationToken::new());

    let resp = router(srv)
        .oneshot(post_request(
            "SessionClear",
            json!({ "contextId": "c-active-clear" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert_eq!(v["error"]["message"], "session busy");
    assert!(
        sm.status(&child).await.is_some(),
        "busy clear must not sweep an active workflow child"
    );
}

#[tokio::test]
async fn session_clear_during_run_start_is_atomic() {
    let (srv, sm, backend) = seed_test_server();
    let parent = ContextId::parse("c-clear-atomic").unwrap();
    let child = ContextId::parse("c-clear-atomic::workflow::wf::node::n1").unwrap();
    sm.checkout_child_turn(&parent, &child, AgentId::parse("a").unwrap(), None, None)
        .await
        .expect("child checkout");
    let release_gate = backend.gate_release_session();

    let clear = tokio::spawn({
        let srv = srv.clone();
        async move {
            router(srv)
                .oneshot(post_request(
                    "SessionClear",
                    json!({ "contextId": "c-clear-atomic", "force": true }),
                    "1.0",
                ))
                .await
                .unwrap()
        }
    });

    backend.wait_release_started().await;
    let workflow_runs_locked = srv.workflow_runs().try_lock().is_err();

    release_gate.send(()).unwrap();
    let resp = clear.await.unwrap();
    assert!(
        workflow_runs_locked,
        "SessionClear must hold workflow_runs while sweeping children"
    );
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["result"],
        json!({ "contextId": "c-clear-atomic", "cleared": true, "generation": 0 })
    );
}

#[tokio::test]
async fn session_clear_unknown_context_still_not_found() {
    let (srv, _, _) = seed_test_server();

    let resp = router(srv)
        .oneshot(post_request(
            "SessionClear",
            json!({ "contextId": "nope" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert_eq!(v["error"]["message"], "session not found");
}

#[tokio::test]
async fn session_clear_unknown_ctx_is_not_found() {
    let backend = WarmRecordingBackend::new();
    let registry = FakeRegistry::with_entries(
        "a",
        vec![(bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>)],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry_for_sm: Arc<dyn AgentRegistry> = registry.clone();
    let sm = Arc::new(crate::session_manager::SessionManager::new(
        registry_for_sm,
        std::time::Duration::from_secs(60),
    ));
    let registry_for_srv: Arc<dyn AgentRegistry> = registry;
    let srv = Arc::new(InboundServer::from_coordinator(
        coordinator_with_sm(sm, registry_for_srv, store, Arc::new(AutoApprove), None),
        Arc::new(RegistryRoute {
            default: AgentId::parse("a").unwrap(),
        }),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "a",
    ));

    let resp = router(srv)
        .oneshot(post_request(
            "SessionClear",
            json!({ "contextId": "nope" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], JSONRPC_INVALID_REQUEST);
    assert_eq!(v["error"]["message"], "session not found");
}

#[tokio::test]
async fn followup_uses_bound_backend_after_registry_edit() {
    // Start a task on agent "a" using an IDLE backend so the first stream's
    // producer stays alive — the binding therefore persists. Then "remove" agent
    // "a" from the registry (a future resolve("a") would now fail). A FOLLOW-UP
    // message for the SAME task must still reach the ORIGINAL "a" backend via the
    // bound Arc — NOT unknown-agent, NOT the default. We prove it by asserting the
    // follow-up's first SSE frame carries text "a" (the bound backend's id) and
    // that ONLY the bound "a" instance was (re)prompted — never "b".
    let a = TrackingBackend::new("a", /*idle*/ true);
    let b = TrackingBackend::new("b", /*idle*/ false);
    let a_probe = a.clone();
    let b_probe = b.clone();
    let registry = CountingRegistry::new(
        "a",
        vec![
            (bare_entry("a"), a as Arc<dyn AgentBackend>),
            (bare_entry("b"), b as Arc<dyn AgentBackend>),
        ],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_registry_store(registry.clone(), store.clone(), "a");

    // First message (streaming) on agent "a" with an explicit task id so the
    // follow-up targets the same task. The idle backend keeps the producer (and
    // thus the binding) alive.
    let first = json!({
        "taskId": "t-fu",
        "message": { "text": "go", "metadata": { "a2a-bridge.agent": "a" } }
    });
    let resp = router(srv.clone())
        .oneshot(post_request(methods::SEND_STREAMING_MESSAGE, first, "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Wait until the binding exists AND the first stream's producer has actually
    // prompted "a" (bind-before-spawn means the binding can appear slightly before
    // the prompt fires).
    let task = TaskId::parse("t-fu").unwrap();
    let bindings = srv.bindings().clone();
    let task_c = task.clone();
    wait_until(|| futures::executor::block_on(bindings.lock()).contains_key(&task_c)).await;
    wait_until(|| a_probe.was_prompted()).await;

    // The first message already prompted "a". Clear the flag so the follow-up's
    // dispatch can be attributed to the bound "a" instance in isolation.
    a_probe.clear_prompted();

    // "Remove" agent "a": a future resolve("a") now fails. The bound Arc keeps the
    // original backend reachable for the follow-up.
    registry.remove_agent("a").await;

    // Follow-up for the SAME task (no agent metadata → would route to default "a"
    // and re-resolve, which now fails — but the binding short-circuits that). Drive
    // it through the STREAMING path, NOT unary: the bound "a" is an IDLE backend
    // (one short Text frame, then parks forever with no terminal Done). The unary
    // path does `translator.run(...).collect().await`, which on an idle backend
    // never resolves → a suite-blocking hang. The streaming path instead spawns the
    // producer (which calls `prompt` on the BOUND backend) and returns immediately;
    // we never read the body to completion.
    //
    // We prove the follow-up reached the ORIGINAL bound "a" instance — not the
    // default/unknown re-resolve, not the other agent "b" — by observing that the
    // bound "a" `TrackingBackend` was (re)prompted while "b" was not. The whole
    // follow-up is wrapped in a 5s timeout so any regression (re-resolve failure,
    // wrong backend, or a real hang) fails fast instead of blocking the suite.
    let followup = json!({ "taskId": "t-fu", "message": { "text": "again" } });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let resp = router(srv.clone())
            .oneshot(post_request(
                methods::SEND_STREAMING_MESSAGE,
                followup,
                "1.0",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // The producer is spawned eagerly; wait until the bound "a" backend is
        // (re)prompted. Drop the never-terminating SSE body — we do not read it.
        wait_until(|| a_probe.was_prompted()).await;
        drop(resp);
    })
    .await
    .expect("follow-up must (re)prompt the BOUND 'a' backend within 5s (no hang)");

    // The follow-up reached the ORIGINAL bound "a" instance (it was re-prompted)
    // and NOT the other agent "b" (proving it wasn't a re-resolve to default/other).
    assert!(
        a_probe.was_prompted(),
        "follow-up must (re)prompt the BOUND 'a' backend, not default/unknown"
    );
    assert!(
        !b_probe.was_prompted(),
        "follow-up must NOT reach the other 'b' backend"
    );

    // Both idle streams are still open; drop server-side state by ending.
    drop(srv);
}

#[tokio::test]
async fn cancel_uses_bound_backend_not_default() {
    // Start a task on the NON-default agent "b" (binding created). An inbound
    // tasks/cancel must cancel the "b" backend (the bound instance), NOT the
    // default "a".
    let a = TrackingBackend::new("a", /*idle*/ false);
    let b = TrackingBackend::new("b", /*idle*/ true);
    let a_probe = a.clone();
    let b_probe = b.clone();
    let registry = CountingRegistry::new(
        "a",
        vec![
            (bare_entry("a"), a as Arc<dyn AgentBackend>),
            (bare_entry("b"), b as Arc<dyn AgentBackend>),
        ],
    );
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_registry_store(registry, store, "a");

    // First (streaming, idle) message on agent "b" → binding for "b".
    let first = json!({
        "taskId": "t-cb",
        "message": { "text": "go", "metadata": { "a2a-bridge.agent": "b" } }
    });
    let resp = router(srv.clone())
        .oneshot(post_request(methods::SEND_STREAMING_MESSAGE, first, "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let task = TaskId::parse("t-cb").unwrap();
    let bindings = srv.bindings().clone();
    let task_c = task.clone();
    wait_until(|| futures::executor::block_on(bindings.lock()).contains_key(&task_c)).await;

    // Cancel the task.
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::CANCEL_TASK,
            json!({ "taskId": "t-cb" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    wait_until(|| b_probe.cancelled.load(Ordering::SeqCst)).await;
    assert!(
        b_probe.cancelled.load(Ordering::SeqCst),
        "cancel must reach the BOUND 'b' backend"
    );
    assert!(
        !a_probe.cancelled.load(Ordering::SeqCst),
        "cancel must NOT reach the default 'a' backend"
    );
    drop(srv);
}

#[tokio::test]
async fn binding_and_lease_evicted_on_producer_exit() {
    // Start AND complete a local task (non-idle backend → producer exits cleanly).
    // After the producer exits, the binding is removed, the slot's lease is
    // released (lease_count == 0), and the per-session stash is forgotten.
    let a = TrackingBackend::new("a", /*idle*/ false);
    let a_probe = a.clone();
    let registry = CountingRegistry::new("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_registry_store(registry.clone(), store, "a");

    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "taskId": "t-ev", "message": { "text": "go" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // Drain the stream to completion so the producer exits.
    let _ = body_string(resp).await;

    let task = TaskId::parse("t-ev").unwrap();
    let bindings = srv.bindings().clone();
    let task_c = task.clone();
    // Eviction is async (spawned from the guard's Drop); poll for it.
    wait_until(|| !futures::executor::block_on(bindings.lock()).contains_key(&task_c)).await;
    wait_until(|| registry.lease_count("a") == 0).await;
    assert_eq!(
        registry.lease_count("a"),
        0,
        "the slot's lease must be released after the producer exits"
    );
    wait_until(|| a_probe.forgotten.load(Ordering::SeqCst)).await;
    assert!(
        a_probe.forgotten.load(Ordering::SeqCst),
        "eviction must forget the per-session stash"
    );
}

#[tokio::test]
async fn binding_evicted_on_early_disconnect() {
    // Start a streaming task with an IDLE backend (producer stays alive), then
    // drop the SSE receiver mid-stream (client disconnect). The RAII guard must
    // still fire: binding removed AND lease released — proving eviction on the
    // NON-clean exit path.
    let a = TrackingBackend::new("a", /*idle*/ true);
    let registry = CountingRegistry::new("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_registry_store(registry.clone(), store, "a");

    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "taskId": "t-dc", "message": { "text": "go" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let task = TaskId::parse("t-dc").unwrap();
    let bindings = srv.bindings().clone();
    let task_c = task.clone();
    wait_until(|| futures::executor::block_on(bindings.lock()).contains_key(&task_c)).await;
    assert_eq!(
        registry.lease_count("a"),
        1,
        "lease held while task is live"
    );

    // Drop the response (SSE receiver) → client disconnect mid-stream.
    drop(resp);

    let task_c2 = task.clone();
    wait_until(|| !futures::executor::block_on(bindings.lock()).contains_key(&task_c2)).await;
    wait_until(|| registry.lease_count("a") == 0).await;
    assert_eq!(
        registry.lease_count("a"),
        0,
        "the RAII guard must release the lease on early disconnect"
    );
}

fn cold_configure_server(backend: Arc<WarmRecordingBackend>) -> Arc<InboundServer> {
    let registry = CountingRegistry::new(
        "a",
        vec![(bare_entry("a"), backend as Arc<dyn AgentBackend>)],
    );
    build_registry_store(registry, Arc::new(FakeStore::default()), "a")
}

// Exercise the governed claim directly, including Drop while apply is in flight.
async fn bound_cold_claim(srv: &Arc<InboundServer>, task: &str) -> ColdTurnClaim {
    let agent = AgentId::parse("a").unwrap();
    let resolved = srv.registry().resolve(&agent).await.unwrap();
    let claim = ColdTurnClaim {
        registry: srv.registry().clone(),
        entry: resolved.entry,
        backend: resolved.backend,
        lease: Arc::from(resolved.lease),
        bindings: srv.bindings().clone(),
        task: TaskId::parse(task).unwrap(),
        session: mint_cold_session().unwrap(),
        cleaned: Default::default(),
        applying: Default::default(),
    };
    srv.bindings().lock().await.insert(
        claim.task.clone(),
        TaskBinding {
            abort: Default::default(),
            session: claim.session.clone(),
            agent,
            backend: claim.backend.clone(),
            eff: Default::default(),
            lease: claim.lease.clone(),
            billing: None,
        },
    );
    claim
}

async fn capped_cleanup_case(drop_applying: Option<bool>) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let backend = WarmRecordingBackend::new();
            let running = TrackingBackend::new("b", true);
            let registry = CountingRegistry::new("a", vec![
                (bare_entry("a"), backend.clone() as Arc<dyn AgentBackend>),
                (bare_entry("b"), running.clone() as Arc<dyn AgentBackend>),
            ]);
            let srv = build_registry_store(registry, Arc::new(FakeStore::default()), "a");
            let response_b = router(srv.clone()).oneshot(post_request(
                methods::SEND_STREAMING_MESSAGE,
                json!({"taskId":"cleanup-b", "message":{"text":"go", "metadata":{"a2a-bridge.agent":"b"}}}),
                "1.0",
            )).await.unwrap();
            await_binding(&srv, "cleanup-b", true).await;
            let (finish_c, gate) = oneshot::channel();
            *backend.stream_gate.lock().unwrap() = Some(gate);
            let response_c = router(srv.clone()).oneshot(post_request(
                methods::SEND_STREAMING_MESSAGE,
                json!({"taskId":"cleanup-c", "message":{"text":"go"}}), "1.0",
            )).await.unwrap();
            wait_until(|| backend.sessions.lock().unwrap().len() == 1).await;
            let session_c = backend.sessions.lock().unwrap()[0].clone();
            let claim = bound_cold_claim(&srv, "cleanup-a").await;
            let session_a = claim.session.clone();
            let (release_a, gate) = oneshot::channel();
            let forget = drop_applying == Some(false);
            if forget {
                *backend.forget_gate.lock().unwrap() = Some(gate);
            } else {
                *backend.release_gate.lock().unwrap() = Some(gate);
            }
            let cleanup = if let Some(applying) = drop_applying {
                claim.applying.store(applying, Ordering::SeqCst);
                drop(claim);
                None
            } else {
                let cleanup = claim.start_cleanup();
                assert!(claim.cleaned.load(Ordering::SeqCst));
                drop(claim);
                Some(cleanup)
            };
            if forget {
                backend.forget_entered.notified().await;
            } else {
                backend.wait_release_started().await;
            }

            // All three operations must finish BEFORE the parked cleanup is released.
            let canceled = spawn_cancel(&srv, "cleanup-b").await.unwrap().unwrap();
            assert!(body_string(canceled).await.contains("TASK_STATE_CANCELED"));
            assert!(running.cancelled.load(Ordering::SeqCst));
            let independent = router(srv.clone()).oneshot(post_request(
                methods::SEND_MESSAGE,
                json!({"taskId":"cleanup-d", "message":{"text":"go"}}), "1.0",
            )).await.unwrap();
            assert!(body_string(independent).await.contains("TASK_STATE_COMPLETED"));
            finish_c.send(()).unwrap();
            assert!(body_string(response_c).await.contains("TASK_STATE_COMPLETED"));
            await_binding(&srv, "cleanup-c", false).await;
            wait_until(|| backend.forgotten().contains(&session_c)).await;
            assert!(srv.bindings().lock().await[&TaskId::parse("cleanup-a").unwrap()].lease.is_retired());

            release_a.send(()).unwrap();
            if let Some(cleanup) = cleanup {
                assert_eq!(cleanup.await.unwrap().unwrap(), BackendCleanupDispositionV1::Complete);
            }
            if forget {
                wait_until(|| backend.forgotten().contains(&session_a.as_str().to_owned())).await;
            } else {
                backend.release_finished.notified().await;
            }
            await_binding(&srv, "cleanup-a", false).await;
            assert_eq!(backend.forgotten().iter().filter(|s| *s == session_a.as_str()).count(), 1);
            drop(response_b);
        }).await.expect("cancel, bind and eviction must finish while capped cleanup is parked");
}

#[tokio::test]
async fn capped_cleanup_does_not_block_others() {
    capped_cleanup_case(None).await;
}

#[tokio::test]
async fn capped_drop_fallback_does_not_block_others() {
    for applying in [false, true] {
        capped_cleanup_case(Some(applying)).await;
    }
}

#[tokio::test]
async fn cleanup_in_progress_refuses_same_task() {
    use bridge_core::{accounting::AccountingV1, governance::*};
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let backend = WarmRecordingBackend::new();
        let server = Arc::try_unwrap(cold_configure_server(backend.clone()))
            .ok()
            .unwrap();
        let coordinator = Arc::try_unwrap(server.coordinator).ok().unwrap();
        let accounting = AccountingV1 {
            budget_policy: Some(Arc::new(
                BudgetPolicyV1::new(
                    vec![BudgetRuleV1 {
                        id: "cap".into(),
                        selector: BudgetSelectorV1::EachRequest,
                        limits: BudgetLimitsV1 {
                            turns: Some(10),
                            terminal_tokens: None,
                        },
                    }],
                    vec![],
                )
                .unwrap(),
            )),
            ..AccountingV1::new(coordinator.task_store())
        };
        let srv = Arc::new(InboundServer {
            coordinator: Arc::new(coordinator.with_accounting(accounting)),
            ..server
        });
        let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = identity.execution_id.as_str();
        let claim = bound_cold_claim(&srv, task).await;
        let (release, gate) = oneshot::channel();
        *backend.release_gate.lock().unwrap() = Some(gate);
        let cleanup = claim.start_cleanup();
        backend.wait_release_started().await;
        assert!(srv.bindings().lock().await[&claim.task].lease.is_retired());
        for method in [methods::SEND_MESSAGE, methods::SEND_STREAMING_MESSAGE] {
            let response = router(srv.clone())
                .oneshot(post_request(
                    method,
                    liveness_unary_msg(&identity, json!({})),
                    "1.0",
                ))
                .await
                .unwrap();
            let body = body_string(response).await;
            assert!(body.contains("budget refused"), "{body}");
            assert!(backend.configured.lock().unwrap().is_empty());
        }
        // An unrelated binding can still publish while release is parked.
        drop(bound_cold_claim(&srv, "cleanup-other").await);
        release.send(()).unwrap();
        cleanup.await.unwrap().unwrap();
        await_binding(&srv, task, false).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cleanup_never_releases_successor() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for forget in [false, true] {
            for publish_before in [false, true] {
                let backend = WarmRecordingBackend::new();
                let srv = cold_configure_server(backend.clone());
                let claim = bound_cold_claim(&srv, "cleanup-race").await;
                let task = claim.task.clone();
                let session = claim.session.clone();
                // Reuse the lease deliberately: the session check must also protect A'.
                let successor_session = mint_cold_session().unwrap();
                let successor_lease = claim.lease.clone();
                let successor = || TaskBinding {
                    abort: Default::default(),
                    session: successor_session.clone(),
                    agent: AgentId::parse("a").unwrap(),
                    backend: backend.clone(),
                    eff: Default::default(),
                    lease: successor_lease.clone(),
                    billing: None,
                };
                let (release, gate) = oneshot::channel();
                if forget {
                    *backend.forget_gate.lock().unwrap() = Some(gate);
                } else {
                    *backend.release_gate.lock().unwrap() = Some(gate);
                }
                let mut bindings = srv.bindings().lock().await;
                if publish_before {
                    bindings.insert(task.clone(), successor());
                }
                let cleanup = if forget {
                    drop(claim);
                    None
                } else {
                    Some(claim.start_cleanup())
                };
                drop(bindings);
                if forget && publish_before {
                    // The unowned Drop path must skip forgetting altogether.
                    wait_until(|| Arc::strong_count(&successor_lease) == 2).await;
                    assert!(backend.forgotten().is_empty());
                    let bindings = srv.bindings().lock().await;
                    assert_eq!(bindings[&task].session, successor_session);
                    assert!(Arc::ptr_eq(&bindings[&task].lease, &successor_lease));
                    continue;
                }
                if forget {
                    backend.forget_entered.notified().await;
                } else {
                    backend.wait_release_started().await;
                }
                if !publish_before {
                    srv.bindings()
                        .lock()
                        .await
                        .insert(task.clone(), successor());
                }
                release.send(()).unwrap();
                if let Some(cleanup) = cleanup {
                    assert_eq!(
                        cleanup.await.unwrap().unwrap(),
                        BackendCleanupDispositionV1::Complete
                    );
                }
                wait_until(|| backend.forgotten() == [session.as_str()]).await;
                let bindings = srv.bindings().lock().await;
                assert_eq!(bindings[&task].session, successor_session);
                assert!(Arc::ptr_eq(&bindings[&task].lease, &successor_lease));
            }
        }
    })
    .await
    .expect("old cleanup must leave its successor binding and session untouched");
}

async fn cold_configure_case(method: &'static str, cancel: bool, successor: bool) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let backend = WarmRecordingBackend::new();
        let srv = cold_configure_server(backend.clone());
        let mut identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
        let task = identity.execution_id.as_str().to_owned();
        for round in 0..=usize::from(successor) {
            let (release, gate) = oneshot::channel();
            *backend.configure_gate.lock().unwrap() = Some(gate);
            let request = tokio::spawn(router(srv.clone()).oneshot(post_request(
                method,
                liveness_unary_msg(&identity, json!({})),
                "1.0",
            )));
            backend.configure_entered.notified().await;
            let session = backend.configured()[round].0.clone();
            if round == 0 && cancel {
                let response = spawn_cancel(&srv, &task).await.unwrap().unwrap();
                assert!(body_string(response).await.contains("TASK_STATE_CANCELED"));
                assert_eq!(backend.cancels(), vec![session.clone()]);
            }
            release.send(()).unwrap();
            let response = request.await.unwrap().unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = body_string(response).await;
            let expected = if round == 0 && cancel {
                "TASK_STATE_CANCELED"
            } else {
                "TASK_STATE_COMPLETED"
            };
            assert!(body.contains(expected), "{body}");
            assert_eq!(
                backend.sessions.lock().unwrap().len(),
                round + usize::from(!cancel)
            );
            await_binding(&srv, &task, false).await;
            assert!(srv.pending_cold.lock().unwrap().is_empty());
            wait_until(|| backend.forgotten().contains(&session)).await;
            identity.attempt_id = bridge_core::ids::AttemptId::mint().unwrap();
        }
        if successor {
            let sessions = backend.configured.lock().unwrap();
            assert_ne!(sessions[0].0, sessions[1].0);
        }
    })
    .await
    .expect("cold configure test must finish");
}

#[tokio::test]
async fn stale_pending_configure_cannot_publish_or_remove_successor() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let backend = WarmRecordingBackend::new();
        let srv = cold_configure_server(backend.clone());
        let routed = srv
            .gate(
                &HeaderMap::new(),
                &json!({"taskId":"pending-replacement", "message":{"text":"go"}}),
            )
            .unwrap();
        let (release, gate) = oneshot::channel();
        *backend.configure_gate.lock().unwrap() = Some(gate);
        let agent = AgentId::parse("a").unwrap();
        let mut call = Box::pin(resolve_configure_bind(
            &srv,
            &agent,
            &routed,
            None,
            None,
            direct_diagnostic_observer(),
            None,
            None,
        ));
        tokio::select! {
            _ = backend.configure_entered.notified() => {},
            _ = &mut call => panic!("configure did not hold"),
        }
        let newer_session = mint_cold_session().unwrap();
        {
            let _bindings = srv.bindings().lock().await;
            let mut pending = srv.pending_cold.lock().unwrap();
            let old = pending.remove(&routed.task).unwrap();
            assert_ne!(old.session, newer_session);
            pending.insert(
                routed.task.clone(),
                PendingCold {
                    session: newer_session.clone(),
                    ..old
                },
            );
        }
        release.send(()).unwrap();
        assert!(
            call.await.is_err(),
            "old configure published over a newer pending incarnation"
        );
        assert!(!srv.bindings().lock().await.contains_key(&routed.task));
        let mut pending = srv.pending_cold.lock().unwrap();
        assert_eq!(
            pending[&routed.task].session, newer_session,
            "old guard removed newer pending incarnation"
        );
        pending.remove(&routed.task);
        assert!(pending.is_empty());
    })
    .await
    .expect("stale configure must settle");
}

#[tokio::test]
async fn cancel_during_cold_configure() {
    for method in [methods::SEND_STREAMING_MESSAGE, methods::SEND_MESSAGE] {
        cold_configure_case(method, true, false).await;
    }
}

#[tokio::test]
async fn no_cancel_control() {
    for method in [methods::SEND_STREAMING_MESSAGE, methods::SEND_MESSAGE] {
        cold_configure_case(method, false, false).await;
    }
}

#[tokio::test]
async fn stale_cancel_does_not_poison_successor() {
    cold_configure_case(methods::SEND_STREAMING_MESSAGE, true, true).await;
}

#[tokio::test]
async fn cancel_after_publication() {
    let backend = WarmRecordingBackend::new();
    let srv = cold_configure_server(backend.clone());
    let routed = srv
        .gate(
            &HeaderMap::new(),
            &json!({"taskId": "t-published", "message": {"text": "go"}}),
        )
        .unwrap();
    let dispatch = resolve_configure_bind(
        &srv,
        &AgentId::parse("a").unwrap(),
        &routed,
        None,
        None,
        direct_diagnostic_observer(),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(srv.pending_cold.lock().unwrap().is_empty());
    let response = spawn_cancel(&srv, "t-published").await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        backend.cancels(),
        vec![dispatch.session.as_str().to_owned()]
    );
    drop(dispatch);
}

// ---- Idle adapter retirement: served operations keep their backend leased ----
//
// The REAL registry with `[server] adapter_idle_ttl_secs` on retires a backend once its slot
// has had zero leases for the TTL, so every served use of a backend must co-hold a lease.
// Paused clock: each `sleep` lets the idle watcher run to (or past) its deadline.

const ADAPTER_IDLE_TTL: std::time::Duration = std::time::Duration::from_millis(50);

/// Prompt emits one frame then idles (keeping its producer alive); `cancel` announces itself on
/// `cancel_entered` and parks until `cancel_gate`; `retire()` calls are counted.
#[derive(Default)]
struct GatedCancelBackend {
    prompts: AtomicUsize,
    cancel_entered: tokio::sync::Notify,
    cancel_gate: tokio::sync::Notify,
    retired: AtomicUsize,
}

#[async_trait::async_trait]
impl AgentBackend for GatedCancelBackend {
    async fn prompt(&self, _s: &SessionId, _p: Vec<Part>) -> Result<BackendStream, BridgeError> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        Ok(Box::pin(async_stream::stream! {
            yield Ok(Update::Text("busy".into()));
            futures::future::pending::<()>().await;
        }))
    }
    async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
        self.cancel_entered.notify_one();
        self.cancel_gate.notified().await;
        Ok(())
    }
    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        Ok(BackendResourceFlightV1::LegacyV2)
    }
    async fn retire(&self) -> Result<(), BridgeError> {
        self.retired.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn idle_retiring_server(backend: Arc<GatedCancelBackend>) -> Arc<InboundServer> {
    let snapshot = RegistrySnapshot {
        billing_identities: vec![],
        default: AgentId::parse("a").unwrap(),
        entries: vec![bare_entry("a")],
        allowed_cmds: vec!["fake".into()],
    };
    let spawn: bridge_registry::registry::SpawnFn = Arc::new(move |_entry| {
        let backend = backend.clone();
        Box::pin(async move { Ok(backend as Arc<dyn AgentBackend>) })
    });
    let registry = bridge_registry::registry::Registry::new(snapshot, spawn)
        .unwrap()
        .with_idle_ttl(ADAPTER_IDLE_TTL);
    build_registry_store(Arc::new(registry), Arc::new(FakeStore::default()), "a")
}

async fn await_binding(srv: &InboundServer, task: &str, present: bool) {
    let task = TaskId::parse(task).unwrap();
    for _ in 0..200 {
        if srv.bindings().lock().await.contains_key(&task) == present {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!(
        "binding for {} never became present={present}",
        task.as_str()
    );
}

async fn await_prompts(backend: &GatedCancelBackend, want: usize) {
    for _ in 0..200 {
        if backend.prompts.load(Ordering::SeqCst) >= want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!("backend never reached {want} prompts");
}

fn spawn_cancel(
    srv: &Arc<InboundServer>,
    task: &str,
) -> tokio::task::JoinHandle<Result<Response, std::convert::Infallible>> {
    tokio::spawn(router(srv.clone()).oneshot(post_request(
        methods::CANCEL_TASK,
        json!({ "taskId": task }),
        "1.0",
    )))
}

#[tokio::test(start_paused = true)]
async fn cancel_without_binding_keeps_its_backend_leased_until_cancel_returns() {
    let backend = Arc::new(GatedCancelBackend::default());
    let srv = idle_retiring_server(backend.clone());

    // No binding: the fallback resolves (and spawns) the default agent for the cancel.
    let cancel = spawn_cancel(&srv, "t-nb");
    backend.cancel_entered.notified().await;
    tokio::time::sleep(ADAPTER_IDLE_TTL * 4).await;
    assert_eq!(
        backend.retired.load(Ordering::SeqCst),
        0,
        "an in-flight cancel must keep its backend leased past the idle TTL"
    );

    backend.cancel_gate.notify_one();
    assert_eq!(cancel.await.unwrap().unwrap().status(), StatusCode::OK);
    tokio::time::sleep(ADAPTER_IDLE_TTL * 2).await;
    assert_eq!(
        backend.retired.load(Ordering::SeqCst),
        1,
        "once the cancel's lease drops, the idle adapter retires"
    );
}

#[tokio::test(start_paused = true)]
async fn cancel_keeps_bound_backend_leased_across_binding_eviction() {
    let backend = Arc::new(GatedCancelBackend::default());
    let srv = idle_retiring_server(backend.clone());

    // First message binds "t-ce"; its idle prompt keeps the producer (and binding) alive.
    let stream = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "taskId": "t-ce", "message": { "text": "go" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    await_binding(&srv, "t-ce", true).await;

    let cancel = spawn_cancel(&srv, "t-ce");
    backend.cancel_entered.notified().await;
    // The producer exits (client disconnect) and evicts the binding — dropping the binding's
    // lease — while the cancel is still driving the bound backend.
    drop(stream);
    await_binding(&srv, "t-ce", false).await;
    tokio::time::sleep(ADAPTER_IDLE_TTL * 4).await;
    assert_eq!(
        backend.retired.load(Ordering::SeqCst),
        0,
        "the cancel co-holds the bound lease past the binding's eviction"
    );

    backend.cancel_gate.notify_one();
    assert_eq!(cancel.await.unwrap().unwrap().status(), StatusCode::OK);
    tokio::time::sleep(ADAPTER_IDLE_TTL * 2).await;
    assert_eq!(backend.retired.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn follow_up_turn_keeps_bound_backend_leased_after_first_producer_evicts() {
    let backend = Arc::new(GatedCancelBackend::default());
    let srv = idle_retiring_server(backend.clone());

    let first = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "taskId": "t-fl", "message": { "text": "go" } }),
            "1.0",
        ))
        .await
        .unwrap();
    await_binding(&srv, "t-fl", true).await;
    // The follow-up reuses the binding; its own idle prompt keeps its producer alive.
    let follow_up = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "taskId": "t-fl", "message": { "text": "again" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(follow_up.status(), StatusCode::OK);
    await_prompts(&backend, 2).await;

    // The first producer exits and evicts the binding while the follow-up still runs.
    drop(first);
    await_binding(&srv, "t-fl", false).await;
    tokio::time::sleep(ADAPTER_IDLE_TTL * 4).await;
    assert_eq!(
        backend.retired.load(Ordering::SeqCst),
        0,
        "the follow-up turn co-holds the bound lease"
    );

    drop(follow_up);
    tokio::time::sleep(ADAPTER_IDLE_TTL * 2).await;
    assert_eq!(backend.retired.load(Ordering::SeqCst), 1);
}

// ---- Task 5 (session_cwd increment): parse + validate a2a-bridge.cwd ----

#[test]
fn cwd_metadata_parsed() {
    // Present + valid absolute path → Some(SessionCwd) matching the value.
    let p = serde_json::json!({
        "message": {
            "metadata": {
                "a2a-bridge.cwd": "/abs/repo"
            }
        }
    });
    let cwd = session_cwd_from_params(&p, None)
        .expect("valid absolute cwd must parse OK")
        .expect("present cwd key must return Some");
    assert_eq!(
        cwd,
        bridge_core::SessionCwd::parse("/abs/repo").unwrap(),
        "parsed SessionCwd must equal the expected value"
    );
    // Absent key → None (no behavior change for callers that omit it).
    let p_absent = serde_json::json!({ "message": { "text": "hi" } });
    assert!(
        session_cwd_from_params(&p_absent, None)
            .expect("absent cwd must not error")
            .is_none(),
        "absent a2a-bridge.cwd must yield None"
    );
}

#[test]
fn cwd_relative_rejected() {
    // A relative path must be rejected before reaching the backend.
    let p = serde_json::json!({
        "message": {
            "metadata": {
                "a2a-bridge.cwd": "rel/path"
            }
        }
    });
    match session_cwd_from_params(&p, None) {
        Err(BridgeError::InvalidRequest {
            field: "a2a-bridge.cwd",
        }) => {}
        other => panic!(
            "relative cwd must return InvalidRequest{{field:\"a2a-bridge.cwd\"}}, got: {other:?}"
        ),
    }
}

#[test]
fn cwd_allowed_root_enforced() {
    let mk = |cwd: &str| {
        serde_json::json!({
            "message": {
                "metadata": { "a2a-bridge.cwd": cwd }
            }
        })
    };

    // /work/r is under /work → accepted.
    assert!(
        session_cwd_from_params(&mk("/work/r"), Some("/work"))
            .expect("/work/r under /work must be OK")
            .is_some(),
        "/work/r must be accepted when root=/work"
    );

    // /other is NOT under /work → rejected.
    match session_cwd_from_params(&mk("/other"), Some("/work")) {
            Err(BridgeError::InvalidRequest { field: "a2a-bridge.cwd" }) => {}
            other => panic!(
                "/other outside /work must return InvalidRequest{{field:\"a2a-bridge.cwd\"}}, got: {other:?}"
            ),
        }

    // /work-evil is not under /work (component-wise check must not match str prefix).
    match session_cwd_from_params(&mk("/work-evil"), Some("/work")) {
        Err(BridgeError::InvalidRequest {
            field: "a2a-bridge.cwd",
        }) => {}
        other => {
            panic!("/work-evil must be rejected (component-wise, not str-prefix), got: {other:?}")
        }
    }
}

// ---- Task 6: single-agent dispatch applies per-request cwd + warm-reuse ----

/// Build params for a unary SendMessage selecting `agent`, with optional model
/// override and optional per-request cwd (Task 6 dispatch tests).
fn agent_params_cwd(agent: &str, model: Option<&str>, cwd: Option<&str>) -> Value {
    agent_params_cwd_task(agent, model, cwd, None)
}

/// Like `agent_params_cwd` but also injects an explicit `taskId` into the params
/// so the request bypasses the "task-1" fallback and hits its own binding slot.
/// Pass distinct task ids to prevent two requests from sharing the binding cache.
fn agent_params_cwd_task(
    agent: &str,
    model: Option<&str>,
    cwd: Option<&str>,
    task_id: Option<&str>,
) -> Value {
    let mut md = json!({ "a2a-bridge.agent": agent });
    if let Some(m) = model {
        md["a2a-bridge.model"] = json!(m);
    }
    if let Some(c) = cwd {
        md["a2a-bridge.cwd"] = json!(c);
    }
    let mut params = json!({ "message": { "text": "go", "metadata": md } });
    if let Some(tid) = task_id {
        params["taskId"] = json!(tid);
    }
    params
}

#[tokio::test]
async fn single_agent_dispatch_applies_cwd() {
    // A unary message/send with `a2a-bridge.cwd="/req"` must cause
    // `configure_session` to receive a `SessionSpec` where `cwd ==
    // Some(SessionCwd::parse("/req"))`. This proves the per-request cwd flows
    // from `RoutedCall.session_cwd` all the way into the backend mint call.
    let (a, a_spec) = RecordingBackend::new("a");
    let registry =
        FakeRegistry::with_entries("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
    let srv = build_registry(registry, "a");

    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            agent_params_cwd("a", None, Some("/req")),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = body_string(resp).await;

    let spec = a_spec
        .lock()
        .unwrap()
        .clone()
        .expect("configure_session must have run");
    assert_eq!(
        spec.cwd,
        Some(bridge_core::SessionCwd::parse("/req").unwrap()),
        "per-request cwd must reach configure_session as spec.cwd"
    );
}

#[tokio::test]
async fn per_request_cwd_does_not_respawn() {
    // Two sequential unary sends to the SAME agent, each carrying a DIFFERENT
    // `a2a-bridge.cwd`, and each carrying a DISTINCT `taskId` so neither request
    // hits the other's binding cache — both independently exercise the full
    // resolve path through the registry.
    //
    // The invariant: the backend is "spawned" (first-activated) exactly ONCE.
    // Both requests see the same warm process slot even though the cwd differs,
    // because `session_cwd` is a mint-time session param, NOT part of the
    // backend's spawn/identity key.
    //
    // Regression guard: if per-request cwd were (wrongly) threaded into the
    // spawn key, a second distinct cwd would require a second backend instance →
    // `spawn_count` would reach 2, failing this assertion.
    let a = TrackingBackend::new("a", /*idle*/ false);
    let registry = CountingRegistry::new("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let srv = build_registry_store(registry.clone(), store, "a");

    // Request 1: task-a, cwd=/repo-a.  Goes through the full resolve path
    // (no prior binding) and activates the backend for the first time.
    let resp1 = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            agent_params_cwd_task("a", None, Some("/repo-a"), Some("task-a")),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let _ = body_string(resp1).await;

    // Request 2: task-b, cwd=/repo-b — a DIFFERENT task id and a DIFFERENT cwd.
    // Because the task id differs, this request has no binding cache entry and
    // also goes through the full resolve path.  The backend must be REUSED, not
    // re-spawned, proving cwd is not part of the spawn identity key.
    let resp2 = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_MESSAGE,
            agent_params_cwd_task("a", None, Some("/repo-b"), Some("task-b")),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let _ = body_string(resp2).await;

    // Both requests went through resolve() (2 calls total — one per new task).
    assert_eq!(
        registry.resolve_call_count("a"),
        2,
        "each distinct task must go through resolve() independently"
    );
    // But the backend was only ever spawned ONCE — the second resolve reused the
    // warm process slot.  Would be 2 if cwd were (wrongly) a spawn key.
    assert_eq!(
        registry.spawn_count("a"),
        1,
        "changing a2a-bridge.cwd must NOT spawn a new backend; \
             the warm process is shared across distinct cwds (only the ACP session mint differs)"
    );
}

// ---- Task 7: SubscribeToTask dispatch + handler skeleton ----

use bridge_core::task_store::TaskStore as _;

/// Build a server with a MemoryTaskStore for the reattach tests (the durable
/// task_store is what `subscribe_to_task` consults for task lookup).
fn build_with_task_store(
    task_store: std::sync::Arc<dyn bridge_core::task_store::TaskStore>,
) -> Arc<InboundServer> {
    build_with_task_and_session_store(task_store, Arc::new(FakeStore::default()))
}

fn build_with_task_and_session_store(
    task_store: std::sync::Arc<dyn bridge_core::task_store::TaskStore>,
    session_store: std::sync::Arc<dyn SessionStore>,
) -> Arc<InboundServer> {
    let coord = coordinator_over(
        FakeRegistry::single("kiro", FakeBackend::new()),
        session_store,
        Arc::new(AutoApprove),
        None,
        std::collections::HashMap::new(),
        task_store,
        None,
        None,
        None,
    );
    Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(AlwaysKiro),
        Arc::new(AlwaysGrant),
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ))
}

fn build_with_attempt_history(
    history: Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
    auth: Arc<dyn AuthMiddleware>,
) -> Arc<InboundServer> {
    let coord = coordinator_over_with_workflow_history(
        FakeRegistry::single("kiro", FakeBackend::new()),
        Arc::new(FakeStore::default()),
        Arc::new(AutoApprove),
        None,
        std::collections::HashMap::new(),
        Arc::new(bridge_core::task_store::MemoryTaskStore::new()),
        None,
        None,
        None,
        Ok(history),
    );
    Arc::new(InboundServer::from_coordinator(
        coord,
        Arc::new(AlwaysKiro),
        auth,
        "http://localhost:8080",
        Arc::new(NoDelegation),
        "kiro",
    ))
}

fn recovery_reservation(
    identity: bridge_core::ids::AttemptIdentity,
) -> bridge_core::workflow_history::AttemptReservation {
    let task_id = TaskId::parse(identity.execution_id.as_str().to_owned()).unwrap();
    bridge_core::workflow_history::AttemptReservation {
        identity,
        task_id: Some(task_id),
        workflow: "direct".into(),
        task_class: "direct".into(),
        surface: bridge_core::workflow_history::ExecutionSurface::DirectUnary,
        policy: "r2f0a".into(),
        workload_fingerprint: "shape-recovery".into(),
        started_ms: 1_000,
        workload_fingerprint_complete: true,
        prompt_acceptance: "not_dispatched".into(),
        pinned: false,
    }
}

fn recovery_terminal() -> bridge_core::workflow_history::AttemptTerminal {
    bridge_core::workflow_history::AttemptTerminal {
        completed_ms: 2_000,
        work_ms: 1,
        end_to_end_ms: 1,
        queue_ms: 0,
        cancellation_ms: 0,
        cleanup_ms: 0,
        finalization_ms: 0,
        outcome: "failed".into(),
        terminal_reason: "transport_lost".into(),
        producer_terminal: "unknown".into(),
        final_message: "unknown".into(),
        process_liveness: "unknown".into(),
        terminal_evidence_capability: "unsupported".into(),
        terminal_evidence_version: "none".into(),
        terminal_evidence_source: "none".into(),
        terminal_evidence_complete: false,
        terminal_evidence_counts: Default::default(),
        degraded: true,
        prompt_acceptance: "unknown".into(),
        cleanup_disposition: "unknown".into(),
        node_counts: bridge_core::workflow_history::NodeCounts::default(),
        policy_trigger_json: None,
        phase_durations: Vec::new(),
        telemetry_complete: false,
        monotonic_clock: true,
    }
}

async fn attempt_status_response(srv: Arc<InboundServer>, attempt_id: &str) -> (StatusCode, Value) {
    let response = router(srv)
        .oneshot(post_request(
            "AttemptStatus",
            json!({ "attemptId": attempt_id }),
            "1.0",
        ))
        .await
        .unwrap();
    let status = response.status();
    let body = body_string(response).await;
    (status, serde_json::from_str(&body).unwrap())
}

#[tokio::test]
async fn attempt_status_recovers_exact_live_terminal_interrupted_and_degraded_rows() {
    let history = Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    let live_identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    history
        .reserve(&recovery_reservation(live_identity.clone()))
        .await
        .unwrap();
    let server = build_with_attempt_history(history.clone(), Arc::new(AlwaysGrant));

    // A synchronous response can be lost while the owner is still active;
    // querying the same running server must expose the exact accepted row.
    let (status, active) =
        attempt_status_response(server.clone(), live_identity.attempt_id.as_str()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        active["result"]["attempt"]["reservation"]["identity"]["attempt_id"],
        live_identity.attempt_id.as_str()
    );
    assert!(active["result"]["attempt"]["terminal"].is_null());

    let terminal = recovery_terminal();
    history
        .terminalize(&live_identity.attempt_id, &terminal)
        .await
        .unwrap();
    let (_, recovered) =
        attempt_status_response(server.clone(), live_identity.attempt_id.as_str()).await;
    assert_eq!(
        recovered["result"]["attempt"]["terminal"]["terminal_reason"],
        "transport_lost"
    );
    assert_eq!(recovered["result"]["attempt"]["terminal"]["degraded"], true);

    let interrupted_identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    history
        .reserve(&recovery_reservation(interrupted_identity.clone()))
        .await
        .unwrap();
    assert_eq!(history.interrupt_active(3_000).await.unwrap(), 1);
    let (_, interrupted) =
        attempt_status_response(server.clone(), interrupted_identity.attempt_id.as_str()).await;
    assert_eq!(
        interrupted["result"]["attempt"]["terminal"]["outcome"],
        "interrupted"
    );

    let unknown = "attempt-ffffffffffffffffffffffffffffffff";
    let (status, missing) = attempt_status_response(server, unknown).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(missing.get("error").is_some());

    let refusing = build_with_attempt_history(history, Arc::new(RejectAuth));
    let (status, refused) = attempt_status_response(refusing, "malformed").await;
    assert_eq!(status, StatusCode::OK);
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("auth required"));
}

/// (a) SubscribeToTask with NO task id (neither `id` nor `taskId` in params)
/// must return a JSON-RPC invalid-request error.
#[tokio::test]
async fn subscribe_to_task_missing_id_returns_error() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(methods::SUBSCRIBE_TO_TASK, json!({}), "1.0"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(
        v.get("error").is_some(),
        "expected a JSON-RPC error for missing task id, got: {body}"
    );
}

/// (b) SubscribeToTask with an unknown task id must return a not-found JSON-RPC error.
#[tokio::test]
async fn subscribe_to_task_unknown_id_returns_not_found() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let srv = build_with_task_store(store);
    let resp = router(srv)
        .oneshot(post_request(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "id": "no-such-task" }),
            "1.0",
        ))
        .await
        .unwrap();
    // not-found maps to RejectRequest => INVALID_REQUEST => 400
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(
        v.get("error").is_some(),
        "expected a JSON-RPC error for unknown task id, got: {body}"
    );
}

/// (c) I3 wire-conformance: a SubscribeToTask with the standard a2a-lf field
/// `{"id": "<known-task-id>"}` (a task that exists in the store) is ACCEPTED —
/// the response is an event-stream (SSE), NOT a JSON-RPC error.
/// This test would FAIL if the handler read only `taskId`.
#[tokio::test]
async fn subscribe_to_task_standard_id_field_accepted() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    // Create a task record in the store so the lookup succeeds.
    let now = crate::workflow_sink::now_ms();
    let rec = bridge_core::task_store::TaskRecord {
        id: TaskId::parse("test-task-7c").unwrap(),
        workflow: "test-wf".to_string(),
        status: bridge_core::task_store::TaskRecordStatus::Working,
        result: None,
        error: None,
        created_ms: now,
        updated_ms: now,
        last_artifact_ms: None,
        input: "test input".to_string(),
        workflow_spec_json: None,
        resume_attempts: 0,
        session_cwd: None,
        batch_id: None,
        item_id: None,
        artifacts_purged_at: None,
    };
    store.create(&rec).await.unwrap();

    let srv = build_with_task_store(store);
    // Working task: the working flow requires a live progress hub (Task 9). Insert
    // one so the request is routed to the working flow and yields an SSE response.
    insert_hub(&srv, &TaskId::parse("test-task-7c").unwrap()).await;
    let resp = router(srv)
        .oneshot(post_request(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "id": "test-task-7c" }),
            "1.0",
        ))
        .await
        .unwrap();
    // Must succeed (SSE response, NOT a JSON-RPC error).
    assert_eq!(resp.status(), StatusCode::OK);
    // The response must be an event-stream, not JSON.
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "expected event-stream content type, got: {content_type}"
    );
}

/// (c2) I3 lenient alias: a request carrying the legacy `taskId` field (instead of
/// the standard a2a-lf `id`) is still accepted — locks the `.or_else(taskId)` fallback
/// so a refactor that drops it is caught.
#[tokio::test]
async fn subscribe_to_task_legacy_task_id_alias_accepted() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let now = crate::workflow_sink::now_ms();
    let rec = bridge_core::task_store::TaskRecord {
        id: TaskId::parse("test-task-7c2").unwrap(),
        workflow: "test-wf".to_string(),
        status: bridge_core::task_store::TaskRecordStatus::Working,
        result: None,
        error: None,
        created_ms: now,
        updated_ms: now,
        last_artifact_ms: None,
        input: "test input".to_string(),
        workflow_spec_json: None,
        resume_attempts: 0,
        session_cwd: None,
        batch_id: None,
        item_id: None,
        artifacts_purged_at: None,
    };
    store.create(&rec).await.unwrap();

    let srv = build_with_task_store(store);
    // Working task: the working flow requires a live progress hub (Task 9).
    insert_hub(&srv, &TaskId::parse("test-task-7c2").unwrap()).await;
    let resp = router(srv)
        .oneshot(post_request(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "taskId": "test-task-7c2" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "the taskId alias must be accepted; got content type: {content_type}"
    );
}

/// (d) M5: a task id that is NOT in the TaskStore must return a not-found error
/// without falling through to gate() and starting a new run. This distinguishes
/// subscribe_to_task from stream_message (which would mint a new run for any id).
#[tokio::test]
async fn subscribe_to_task_unknown_id_no_gate_fallthrough() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let srv = build_with_task_store(store.clone());
    let resp = router(srv)
        .oneshot(post_request(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "id": "phantom-task" }),
            "1.0",
        ))
        .await
        .unwrap();
    // Must be a not-found error (no run started).
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = body_string(resp).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(
        v.get("error").is_some(),
        "expected a JSON-RPC error for phantom task id, got: {body}"
    );
    // Confirm no new task was created in the store (gate() was NOT called).
    let tasks = store.list(100).await.unwrap();
    assert!(
        tasks.is_empty(),
        "no task should have been created in the store: {:?}",
        tasks
    );
}

// ---- Task 8: snapshot builder + terminal-state flow ----

/// Build a `post_request` and attach a `Last-Event-ID` header for the cursor.
fn post_request_with_cursor(
    method: &str,
    params: Value,
    version: &str,
    cursor: i64,
) -> axum::http::Request<axum::body::Body> {
    axum::http::Request::builder()
        .method("POST")
        .uri("/")
        .header("content-type", "application/json")
        .header(SVC_PARAM_VERSION, version)
        .header("Last-Event-ID", cursor.to_string())
        .body(jsonrpc_body(method, params))
        .unwrap()
}

/// Parse an SSE body into an ordered `Vec<(seq, kind_tag)>`.
/// Control projections intentionally omit an SSE `id`; their durable
/// `data.seq` still participates in ordering without advancing the cursor.
async fn collect_sse_frames(resp: Response) -> Vec<(i64, String)> {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    let mut result = Vec::new();
    for block in body.split("\n\n") {
        let mut id: Option<i64> = None;
        let mut seq: Option<i64> = None;
        let mut kind: Option<String> = None;
        for line in block.lines() {
            if let Some(id_str) = line.strip_prefix("id:") {
                id = id_str.trim().parse().ok();
            } else if let Some(data_str) = line.strip_prefix("data:") {
                let trimmed = data_str.trim();
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    seq = value.get("seq").and_then(|seq| seq.as_i64());
                    kind = value
                        .get("kind")
                        .and_then(|kind| kind.as_str())
                        .map(ToString::to_string);
                }
            }
        }
        if let (Some(seq), Some(kind)) = (seq, kind) {
            if let Some(id) = id {
                assert_eq!(id, seq, "durable SSE id line must equal data.seq");
            }
            result.push((seq, kind));
        }
    }
    result
}

/// Parse the full ordered wire tuple. `None` marks a projection that must
/// not update Last-Event-ID.
async fn collect_sse_wire_tuples(resp: Response) -> Vec<(Option<String>, i64, String, String)> {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    let mut result = Vec::new();
    for block in body.split("\n\n") {
        let mut id: Option<String> = None;
        let mut seq: Option<i64> = None;
        let mut kind: Option<String> = None;
        let mut phase: Option<String> = None;
        for line in block.lines() {
            if let Some(id_str) = line.strip_prefix("id:") {
                id = Some(id_str.trim().to_string());
            } else if let Some(data_str) = line.strip_prefix("data:") {
                let trimmed = data_str.trim();
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    seq = value.get("seq").and_then(|seq| seq.as_i64());
                    kind = value
                        .get("kind")
                        .and_then(|kind| kind.as_str())
                        .map(ToString::to_string);
                    phase = value
                        .get("phase")
                        .and_then(|phase| phase.as_str())
                        .map(ToString::to_string);
                }
            }
        }
        if let (Some(seq), Some(kind), Some(phase)) = (seq, kind, phase) {
            if let Some(id) = id.as_ref() {
                assert_eq!(id, &seq.to_string(), "SSE id line must equal data.seq");
            }
            result.push((id, seq, kind, phase));
        }
    }
    result
}

fn working_record(id: &str) -> bridge_core::task_store::TaskRecord {
    let now = crate::workflow_sink::now_ms();
    bridge_core::task_store::TaskRecord {
        id: bridge_core::ids::TaskId::parse(id).unwrap(),
        workflow: "code-review".to_string(),
        status: bridge_core::task_store::TaskRecordStatus::Working,
        result: None,
        error: None,
        created_ms: now,
        updated_ms: now,
        last_artifact_ms: None,
        input: "test input".to_string(),
        workflow_spec_json: None,
        resume_attempts: 0,
        session_cwd: None,
        batch_id: None,
        item_id: None,
        artifacts_purged_at: None,
    }
}

/// Seed a `MemoryTaskStore` task record in the Working state.
async fn seed_task_record(
    store: &std::sync::Arc<bridge_core::task_store::MemoryTaskStore>,
    task_id: &str,
) -> bridge_core::ids::TaskId {
    let id = bridge_core::ids::TaskId::parse(task_id).unwrap();
    store.create(&working_record(task_id)).await.unwrap();
    id
}

fn operation_id_for_task(task: &bridge_core::ids::TaskId) -> bridge_core::ids::OperationId {
    bridge_core::ids::OperationId::parse(format!("op-{}", task.as_str())).unwrap()
}

fn v2_terminal_and_trigger(
    attempt: &bridge_core::ids::AttemptId,
    node: &bridge_core::ids::NodeId,
) -> (String, String) {
    use bridge_core::execution_policy::{
        FanOutPolicyNameV1, NodeCleanupDispositionV1, NodeCleanupV1, NodePrimaryDispositionV1,
        NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
    };

    let trigger = PolicyTriggerV1 {
        schema_version: 1,
        id: bridge_core::execution_policy::ControlEventIdV1::for_attempt(attempt, 0),
        node: PolicyNodeRefV1::from_node_id(0, node.as_str()),
        policy: FanOutPolicyNameV1::FailFast,
        grace_ms: None,
    };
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
    (
        String::from_utf8(terminal.encode_canonical().unwrap()).unwrap(),
        String::from_utf8(trigger.encode_canonical().unwrap()).unwrap(),
    )
}

fn completed_degraded_attempt_terminal() -> bridge_core::workflow_history::AttemptTerminal {
    bridge_core::workflow_history::AttemptTerminal {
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
        node_counts: bridge_core::workflow_history::NodeCounts {
            failed: 1,
            ..Default::default()
        },
        policy_trigger_json: None,
        phase_durations: Vec::new(),
        telemetry_complete: true,
        monotonic_clock: true,
    }
}

fn serialize_frames(frames: &[crate::reattach::WorkflowProgressFrame]) -> Vec<String> {
    frames
        .iter()
        .map(|frame| serde_json::to_string(frame).unwrap())
        .collect()
}

fn snapshot_tags(frames: &[crate::reattach::WorkflowProgressFrame]) -> Vec<(i64, String)> {
    frames
        .iter()
        .map(|frame| {
            let value = serde_json::to_value(frame).unwrap();
            (
                frame.seq,
                value
                    .get("kind")
                    .and_then(|kind| kind.as_str())
                    .unwrap()
                    .to_string(),
            )
        })
        .collect()
}

struct LegacyFallbackStore {
    inner: std::sync::Arc<bridge_core::task_store::MemoryTaskStore>,
    fail_get: bool,
    fail_locator: bool,
}

#[async_trait::async_trait]
impl bridge_core::harvest::HarvestAuditStore for LegacyFallbackStore {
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
impl bridge_core::task_store::TaskStore for LegacyFallbackStore {
    async fn create(&self, rec: &bridge_core::task_store::TaskRecord) -> Result<(), BridgeError> {
        self.inner.create(rec).await
    }

    async fn set_terminal(
        &self,
        id: &bridge_core::ids::TaskId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        updated_ms: i64,
    ) -> Result<(), BridgeError> {
        self.inner
            .set_terminal(id, status, result, error, updated_ms)
            .await
    }

    async fn get(
        &self,
        id: &bridge_core::ids::TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskRecord>, BridgeError> {
        if self.fail_get {
            Err(BridgeError::StoreFailure)
        } else {
            self.inner.get(id).await
        }
    }

    async fn get_attempt_locator(
        &self,
        task: &bridge_core::ids::TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskAttemptLocator>, BridgeError> {
        if self.fail_locator {
            Err(BridgeError::StoreFailure)
        } else {
            self.inner.get_attempt_locator(task).await
        }
    }

    async fn turn_log_usage_for_task(
        &self,
        task: &bridge_core::ids::TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskUsageAgg>, BridgeError> {
        self.inner.turn_log_usage_for_task(task).await
    }

    async fn list(
        &self,
        limit: usize,
    ) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
        self.inner.list(limit).await
    }

    async fn sweep_interrupted(&self, updated_ms: i64) -> Result<u64, BridgeError> {
        self.inner.sweep_interrupted(updated_ms).await
    }

    async fn cancel_if_working(
        &self,
        id: &bridge_core::ids::TaskId,
        updated_ms: i64,
    ) -> Result<bool, BridgeError> {
        self.inner.cancel_if_working(id, updated_ms).await
    }

    async fn put_node_checkpoint(
        &self,
        task: &bridge_core::ids::TaskId,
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
        task: &bridge_core::ids::TaskId,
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
        task: &bridge_core::ids::TaskId,
        cap: u32,
        now_ms: i64,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        self.inner.claim_resume_attempt(task, cap, now_ms).await
    }

    async fn working_tasks(&self) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
        self.inner.working_tasks().await
    }

    async fn record_node_started(
        &self,
        task: &bridge_core::ids::TaskId,
        node: &bridge_core::ids::NodeId,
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
        task: &bridge_core::ids::TaskId,
        node: &bridge_core::ids::NodeId,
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
        task: &bridge_core::ids::TaskId,
        operation_id: &bridge_core::ids::OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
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
        task: &bridge_core::ids::TaskId,
        operation_id: &bridge_core::ids::OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        attempt_id: &bridge_core::ids::AttemptId,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> Result<i64, BridgeError> {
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

    async fn pending_terminal_projections(
        &self,
    ) -> Result<Vec<bridge_core::task_store::PendingTerminalProjection>, BridgeError> {
        self.inner.pending_terminal_projections().await
    }

    async fn journal_from(
        &self,
        task: &bridge_core::ids::TaskId,
        after_seq: i64,
    ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
        self.inner.journal_from(task, after_seq).await
    }

    async fn progress_snapshot(
        &self,
        task: &bridge_core::ids::TaskId,
    ) -> Result<bridge_core::task_store::TaskProgressSnapshot, BridgeError> {
        self.inner.progress_snapshot(task).await
    }
}

#[tokio::test]
async fn get_task_primary_read_failure_never_falls_back_to_session_heuristic() {
    for has_session_mapping in [false, true] {
        let inner = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
        let task_store = std::sync::Arc::new(LegacyFallbackStore {
            inner,
            fail_get: true,
            fail_locator: false,
        });
        let sessions = std::sync::Arc::new(FakeStore::default());
        let task = bridge_core::ids::TaskId::parse(if has_session_mapping {
            "get-task-fault-mapped"
        } else {
            "get-task-fault-unmapped"
        })
        .unwrap();
        if has_session_mapping {
            sessions
                .put(
                    &task,
                    &bridge_core::ids::SessionId::parse("session-get-task-fault").unwrap(),
                )
                .await
                .unwrap();
        }
        let server = build_with_task_and_session_store(task_store, sessions);
        let response = router(server)
            .oneshot(post_request(
                methods::GET_TASK,
                json!({ "taskId": task.as_str() }),
                "1.0",
            ))
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(body["error"]["code"], JSONRPC_INTERNAL, "{body}");
        assert_eq!(
            body["error"]["message"],
            BridgeError::StoreFailure.client_message(),
            "{body}"
        );
        assert!(body.get("result").is_none(), "{body}");
        assert!(
            body.pointer("/result/task/state").is_none(),
            "a failed primary read must not fabricate a heuristic state: {body}"
        );
    }

    let absent = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let absent_response = router(build_with_task_store(absent))
        .oneshot(post_request(
            methods::GET_TASK,
            json!({ "taskId": "get-task-legitimate-absent" }),
            "1.0",
        ))
        .await
        .unwrap();
    let absent_body: Value = serde_json::from_str(&body_string(absent_response).await).unwrap();
    assert_eq!(
        absent_body["result"]["task"]["state"],
        "TASK_STATE_SUBMITTED"
    );

    let real = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    real.create(&working_record("get-task-real-row"))
        .await
        .unwrap();
    let real_response = router(build_with_task_store(real))
        .oneshot(post_request(
            methods::GET_TASK,
            json!({ "taskId": "get-task-real-row" }),
            "1.0",
        ))
        .await
        .unwrap();
    let real_body: Value = serde_json::from_str(&body_string(real_response).await).unwrap();
    assert_eq!(
        real_body["result"]["task"]["status"]["state"],
        "TASK_STATE_WORKING"
    );
}

#[tokio::test]
async fn public_composition_surfaces_typed_locator_read_failures() {
    let inner = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    inner
        .create(&working_record("incomplete-locator-store-task"))
        .await
        .unwrap();
    let store = std::sync::Arc::new(LegacyFallbackStore {
        inner,
        fail_get: false,
        fail_locator: true,
    });
    let server = build_with_task_store(store);
    let task = bridge_core::ids::TaskId::parse("incomplete-locator-store-task").unwrap();

    let status_error = server
        .coordinator()
        .status(None, Some(task.clone()))
        .await
        .err()
        .expect("locator read failure must surface");
    assert_eq!(status_error, BridgeError::StoreFailure);
    let response = router(server)
        .oneshot(post_request(
            methods::GET_TASK,
            json!({ "taskId": task.as_str() }),
            "1.0",
        ))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(body["error"]["code"], JSONRPC_INTERNAL, "{body}");
    assert_eq!(
        body["error"]["message"],
        BridgeError::StoreFailure.client_message(),
        "{body}"
    );
    assert!(body.get("result").is_none(), "{body}");
}

#[tokio::test]
async fn public_composition_recovery_fails_singular_projection_read_closed() {
    use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};

    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let terminal_node = bridge_core::ids::NodeId::parse("synth").unwrap();
    let graph = WorkflowGraph {
        id: bridge_core::ids::WorkflowId::parse("code-review").unwrap(),
        nodes: vec![WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: terminal_node.clone(),
            agent: AgentId::parse("kiro").unwrap(),
            prompt_template: "{{input}}".into(),
            inputs: Vec::new(),
            retry: None,
            harvest_sanitization: None,
        }],
        panel: None,
        controls: None,
    };
    let mut record = working_record(task.as_str());
    record.workflow_spec_json = Some(bridge_coordinator::detached::encode_workflow_spec(&graph));
    let locator = bridge_core::task_store::TaskAttemptLocator {
        identity: identity.clone(),
        telemetry_unavailable: None,
    };
    let inner = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    inner
        .create_with_attempt_locator(&record, &locator)
        .await
        .unwrap();
    inner
        .put_node_checkpoint(
            &task,
            &terminal_node,
            "recovered output",
            true,
            crate::workflow_sink::now_ms(),
        )
        .await
        .unwrap();

    let history =
        std::sync::Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
    history
        .reserve(&recovery_reservation(identity))
        .await
        .unwrap();
    let store = std::sync::Arc::new(LegacyFallbackStore {
        inner: inner.clone(),
        fail_get: false,
        fail_locator: false,
    });
    assert_eq!(
        store.pending_terminal_projection(&task).await,
        Err(BridgeError::StoreFailure),
        "the custom store deliberately inherits the singular fail-closed read"
    );

    let registry: std::sync::Arc<dyn AgentRegistry> =
        FakeRegistry::single("kiro", FakeBackend::new());
    let task_store: std::sync::Arc<dyn bridge_core::task_store::TaskStore> = store;
    let history_store: std::sync::Arc<dyn WorkflowHistoryStore> = history;
    let coordinator = bridge_coordinator::Coordinator::new(
        std::sync::Arc::new(crate::session_manager::SessionManager::new(
            registry.clone(),
            std::time::Duration::from_secs(60),
        )),
        None,
        std::sync::Arc::new(std::collections::HashMap::new()),
        task_store,
        std::sync::Arc::new(FakeStore::default()),
        std::sync::Arc::new(AutoApprove),
        registry,
        std::sync::Arc::new(bridge_coordinator::clock::SystemClock),
        None,
        None,
        std::sync::Arc::new(bridge_observ::NoopObserver),
        3,
    )
    .with_workflow_history(Ok(history_store));
    let server = std::sync::Arc::new(InboundServer::from_coordinator(
        std::sync::Arc::new(coordinator),
        std::sync::Arc::new(AlwaysKiro),
        std::sync::Arc::new(AlwaysGrant),
        "http://localhost:8080",
        std::sync::Arc::new(NoDelegation),
        "kiro",
    ));

    assert_eq!(
        server.coordinator().resume().await,
        Err(BridgeError::StoreFailure)
    );
    assert!(
        inner
            .pending_terminal_projection(&task)
            .await
            .unwrap()
            .is_some(),
        "recovery must reach the singular read after durably writing the pending projection"
    );
}

#[tokio::test]
async fn eligible_task_folds_journal_byte_identical() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = bridge_core::ids::TaskId::parse("task-fold-eligible").unwrap();
    store
        .create(&working_record("task-fold-eligible"))
        .await
        .unwrap();
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let node_b = bridge_core::ids::NodeId::parse("node-b").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();

    store
        .record_node_started(&task_id, &node_a, &op, now)
        .await
        .unwrap();
    store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap();
    store
        .record_node_started(&task_id, &node_b, &op, now)
        .await
        .unwrap();
    store
        .put_node_checkpoint_sequenced(&task_id, &node_b, &op, "out-b", true, now, None)
        .await
        .unwrap();
    store
        .set_terminal_sequenced(
            &task_id,
            &op,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            now,
        )
        .await
        .unwrap();

    let fi = store.journal_fold_inputs(&task_id).await.unwrap();
    assert!(fi.complete_from_birth);
    assert!(fi.scalars.terminal_seq.is_some());

    let typed = store.progress_snapshot(&task_id).await.unwrap();
    let typed_frames = snapshot_frames(&typed, None);
    let store_dyn: std::sync::Arc<dyn bridge_core::task_store::TaskStore> = store.clone();
    let folded = fold_or_typed_snapshot(&store_dyn, &task_id).await.unwrap();
    let folded_frames = snapshot_frames(&folded.snap, None);
    assert_eq!(
        serialize_frames(&typed_frames),
        serialize_frames(&folded_frames)
    );
}

#[tokio::test]
async fn cancel_if_working_task_uses_typed_fallback() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = bridge_core::ids::TaskId::parse("task-fold-cancel").unwrap();
    store
        .create(&working_record("task-fold-cancel"))
        .await
        .unwrap();
    let node = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    store
        .record_node_started(&task_id, &node, &op, now)
        .await
        .unwrap();
    assert!(store.cancel_if_working(&task_id, now).await.unwrap());

    let fi = store.journal_fold_inputs(&task_id).await.unwrap();
    assert!(fi.complete_from_birth);
    assert_eq!(
        fi.scalars.status,
        bridge_core::task_store::TaskRecordStatus::Canceled
    );
    assert_eq!(fi.scalars.terminal_seq, None);

    let typed = store.progress_snapshot(&task_id).await.unwrap();
    let typed_frames = snapshot_frames(&typed, None);
    let store_dyn: std::sync::Arc<dyn bridge_core::task_store::TaskStore> = store.clone();
    let folded = fold_or_typed_snapshot(&store_dyn, &task_id).await.unwrap();
    let folded_frames = snapshot_frames(&folded.snap, None);
    assert_eq!(
        serialize_frames(&typed_frames),
        serialize_frames(&folded_frames)
    );
}

// Exercises the trait-DEFAULT `journal_fold_inputs` (complete_from_birth=false) via a wrapper
// store that does NOT override it — i.e. the ineligibility a real pre-S6/legacy store hits — NOT
// a stored birth flag of 0 (the inner MemoryTaskStore's create still sets birth=true).
#[tokio::test]
async fn legacy_task_uses_typed_fallback() {
    let inner = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let store = std::sync::Arc::new(LegacyFallbackStore {
        inner,
        fail_get: false,
        fail_locator: false,
    });
    let task_id = bridge_core::ids::TaskId::parse("task-fold-legacy").unwrap();
    store
        .create(&working_record("task-fold-legacy"))
        .await
        .unwrap();
    let node = bridge_core::ids::NodeId::parse("node-a").unwrap();
    store
        .put_node_checkpoint(
            &task_id,
            &node,
            "legacy-out",
            true,
            crate::workflow_sink::now_ms(),
        )
        .await
        .unwrap();

    let fi = store.journal_fold_inputs(&task_id).await.unwrap();
    assert!(!fi.complete_from_birth);
    assert_eq!(fi.scalars.terminal_seq, None);
    assert!(fi.events.is_empty());

    let typed = store.progress_snapshot(&task_id).await.unwrap();
    let typed_frames = snapshot_frames(&typed, None);
    assert_eq!(typed_frames.len(), 1, "legacy typed checkpoint is required");
    let store_dyn: std::sync::Arc<dyn bridge_core::task_store::TaskStore> = store;
    let folded = fold_or_typed_snapshot(&store_dyn, &task_id).await.unwrap();
    let folded_frames = snapshot_frames(&folded.snap, None);
    assert_eq!(
        serialize_frames(&typed_frames),
        serialize_frames(&folded_frames)
    );
}

#[tokio::test]
async fn golden_two_node_run_wire_tuples() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = bridge_core::ids::TaskId::parse("task-golden").unwrap();
    store.create(&working_record("task-golden")).await.unwrap();
    let node_a = bridge_core::ids::NodeId::parse("a").unwrap();
    let node_b = bridge_core::ids::NodeId::parse("b").unwrap();
    let op = bridge_core::ids::OperationId::parse("op-task-golden").unwrap();
    let now = crate::workflow_sink::now_ms();

    let s1 = store
        .record_node_started(&task_id, &node_a, &op, now)
        .await
        .unwrap();
    let s2 = store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap();
    let s3 = store
        .record_node_started(&task_id, &node_b, &op, now)
        .await
        .unwrap();
    let s4 = store
        .put_node_checkpoint_sequenced(&task_id, &node_b, &op, "out-b", true, now, None)
        .await
        .unwrap();
    let s5 = store
        .set_terminal_sequenced(
            &task_id,
            &op,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            now,
        )
        .await
        .unwrap();
    assert_eq!((s1, s2, s3, s4, s5), (1, 2, 3, 4, 5));

    let srv = build_with_task_store(store);
    let resp = router(srv)
        .oneshot(post_request(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "id": "task-golden" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let frames = collect_sse_wire_tuples(resp).await;
    assert_eq!(
        frames,
        vec![
            (
                Some("2".to_string()),
                2,
                "node_finished".to_string(),
                "snapshot".to_string(),
            ),
            (
                Some("4".to_string()),
                4,
                "node_finished".to_string(),
                "snapshot".to_string(),
            ),
            (
                Some("4".to_string()),
                4,
                "snapshot_complete".to_string(),
                "snapshot".to_string(),
            ),
            (
                Some("5".to_string()),
                5,
                "terminal".to_string(),
                "live".to_string(),
            ),
        ],
        "task watch durable cursor contract must remain stable: {frames:?}"
    );
}

#[tokio::test]
async fn rich_snapshot_folds_toolcall_interleaved() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = bridge_core::ids::TaskId::parse("task-rich-fold").unwrap();
    store
        .create(&working_record("task-rich-fold"))
        .await
        .unwrap();
    let node = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();

    let s1 = store
        .record_node_started(&task_id, &node, &op, now)
        .await
        .unwrap();
    let s2 = store
        .record_event_sequenced(
            &task_id,
            &op,
            now,
            bridge_core::orch::OrchEventKind::ToolCall {
                tool_call_id: "t1".to_string(),
                title: "Read file".to_string(),
                kind: "read".to_string(),
                status: "in_progress".to_string(),
                locations: vec!["src/lib.rs".to_string()],
                content: Some(bridge_core::orch::ContentSummary {
                    item_count: 1,
                    preview: "opening".to_string(),
                }),
            },
        )
        .await
        .unwrap();
    let s3 = store
        .record_event_sequenced(
            &task_id,
            &op,
            now,
            bridge_core::orch::OrchEventKind::ToolCallUpdate {
                tool_call_id: "t1".to_string(),
                title: None,
                kind: None,
                status: Some("completed".to_string()),
                locations: None,
                content: None,
            },
        )
        .await
        .unwrap();
    let s4 = store
        .put_node_checkpoint_sequenced(&task_id, &node, &op, "node-out", true, now, None)
        .await
        .unwrap();
    assert_eq!((s1, s2, s3, s4), (1, 2, 3, 4));

    let inputs = store.journal_fold_inputs(&task_id).await.unwrap();
    let snap =
        bridge_core::task_store::fold_journal_to_snapshot(&inputs.events, &inputs.scalars).unwrap();
    let frames = rich_snapshot_frames(&snap, &inputs.events, None);
    assert_eq!(
        snapshot_tags(&frames),
        vec![
            (3, "tool_call".to_string()),
            (4, "node_finished".to_string())
        ]
    );

    let tool_frame = frames.first().unwrap();
    let value = serde_json::to_value(tool_frame).unwrap();
    assert_eq!(value["status"], "completed");
    assert_eq!(value["content_preview"], "opening");
}

#[tokio::test]
async fn rich_snapshot_omits_diagnostic_and_projects_later_frames() {
    use bridge_core::diagnostics::{
        DiagnosticEvent, DiagnosticPhase, DiagnosticRedactor, PersistedPhaseTransition,
        PersistedPhaseTransitionInput, PhaseStatus,
    };
    use bridge_core::orch::{OrchEventKind, ProgressPayload};

    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task = bridge_core::ids::TaskId::parse("task-diagnostic-snapshot").unwrap();
    store
        .create(&working_record("task-diagnostic-snapshot"))
        .await
        .unwrap();
    let operation = operation_id_for_task(&task);
    let node = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let now = crate::workflow_sink::now_ms();
    let diagnostic = DiagnosticEvent::new(
        PersistedPhaseTransition::build(
            PersistedPhaseTransitionInput {
                phase: DiagnosticPhase::Initialize,
                status: PhaseStatus::Started,
                at_ms: now,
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

    let diagnostic_seq = store
        .record_event_sequenced(
            &task,
            &operation,
            now,
            OrchEventKind::Progress {
                progress: ProgressPayload::diagnostic(diagnostic),
            },
        )
        .await
        .unwrap();
    let plan_seq = store
        .record_event_sequenced(
            &task,
            &operation,
            now,
            OrchEventKind::Plan { entries: vec![] },
        )
        .await
        .unwrap();
    let node_seq = store
        .put_node_checkpoint_sequenced(&task, &node, &operation, "done", true, now, None)
        .await
        .unwrap();
    assert_eq!((diagnostic_seq, plan_seq, node_seq), (1, 2, 3));

    let inputs = store.journal_fold_inputs(&task).await.unwrap();
    assert!(matches!(
        inputs.events[0].kind,
        OrchEventKind::Progress { .. }
    ));
    let snapshot =
        bridge_core::task_store::fold_journal_to_snapshot(&inputs.events, &inputs.scalars).unwrap();
    let frames = rich_snapshot_frames(&snapshot, &inputs.events, None);
    assert_eq!(
        snapshot_tags(&frames),
        vec![(2, "plan".into()), (3, "node_finished".into())]
    );
}

#[tokio::test]
async fn rich_snapshot_preserves_exact_v2_terminal_and_trigger_bytes() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let node = bridge_core::ids::NodeId::parse("selected").unwrap();
    let operation = operation_id_for_task(&task);
    let (terminal_json, trigger_json) = v2_terminal_and_trigger(&identity.attempt_id, &node);
    store
        .create_with_attempt_locator(
            &working_record(task.as_str()),
            &bridge_core::task_store::TaskAttemptLocator {
                identity,
                telemetry_unavailable: None,
            },
        )
        .await
        .unwrap();
    store
        .put_node_checkpoint_sequenced_v2(
            &task,
            &node,
            &operation,
            "failed",
            false,
            crate::workflow_sink::now_ms(),
            None,
            &terminal_json,
            Some(&trigger_json),
        )
        .await
        .unwrap();

    let inputs = store.journal_fold_inputs(&task).await.unwrap();
    let snapshot =
        bridge_core::task_store::fold_journal_to_snapshot(&inputs.events, &inputs.scalars).unwrap();
    let frames = rich_snapshot_frames(&snapshot, &inputs.events, None);
    let frame = frames
        .iter()
        .find(|frame| matches!(frame.kind, crate::reattach::FrameKind::NodeFinished { .. }))
        .expect("the selected checkpoint is replayed");
    match &frame.kind {
        crate::reattach::FrameKind::NodeFinished {
            terminal_json: replayed_terminal,
            policy_trigger_json: replayed_trigger,
            ..
        } => {
            assert_eq!(replayed_terminal.as_deref(), Some(terminal_json.as_str()));
            assert_eq!(replayed_trigger.as_deref(), Some(trigger_json.as_str()));
        }
        _ => unreachable!(),
    }
}

#[test]
fn workflow_a2a_events_preserve_structured_metadata() {
    let terminal_json = "{\"schema_version\":1,\"primary\":\"failed\"}";
    let trigger_json = "{\"schema_version\":1,\"policy\":\"fail_fast\"}";
    let node_events = workflow_progress_events(&crate::reattach::FrameKind::NodeFinished {
        node: "selected".into(),
        ok: false,
        output: "failed".into(),
        usage: None,
        terminal_json: Some(terminal_json.into()),
        policy_trigger_json: Some(trigger_json.into()),
    });
    let node_response = crate::sse::event_to_streamresponse(&node_events[0], "task", "ctx");
    let a2a::StreamResponse::StatusUpdate(node_update) = node_response else {
        panic!("node progress must be an A2A status update");
    };
    let metadata = node_update.metadata.expect("node evidence metadata");
    assert_eq!(metadata["a2a-bridge.node"], "selected");
    assert_eq!(metadata["a2a-bridge.node-terminal"], terminal_json);
    assert_eq!(metadata["a2a-bridge.policy-trigger"], trigger_json);

    let terminal_events = workflow_progress_events(&crate::reattach::FrameKind::Terminal {
        outcome: crate::reattach::TerminalOutcome::CompletedDegraded,
        output: String::new(),
    });
    let terminal_response =
        crate::sse::event_to_streamresponse(terminal_events.last().unwrap(), "task", "ctx");
    let a2a::StreamResponse::StatusUpdate(terminal_update) = terminal_response else {
        panic!("terminal progress must be an A2A status update");
    };
    assert_eq!(terminal_update.status.state, a2a::TaskState::Completed);
    assert_eq!(
        terminal_update.metadata.unwrap()["a2a-bridge.workflow-outcome"],
        "completed_degraded"
    );
}

#[tokio::test]
async fn durable_completed_degraded_replays_and_get_task_preserves_exact_evidence() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let node = bridge_core::ids::NodeId::parse("selected").unwrap();
    let operation = operation_id_for_task(&task);
    let (terminal_json, trigger_json) = v2_terminal_and_trigger(&identity.attempt_id, &node);
    let locator = bridge_core::task_store::TaskAttemptLocator {
        identity: identity.clone(),
        telemetry_unavailable: None,
    };
    store
        .create_with_attempt_locator(&working_record(task.as_str()), &locator)
        .await
        .unwrap();
    store
        .put_node_checkpoint_sequenced_v2(
            &task,
            &node,
            &operation,
            "failed",
            false,
            crate::workflow_sink::now_ms(),
            None,
            &terminal_json,
            Some(&trigger_json),
        )
        .await
        .unwrap();
    store
        .set_terminal_sequenced_pending(
            &task,
            &operation,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some(""),
            None,
            crate::workflow_sink::now_ms(),
            &identity.attempt_id,
            &completed_degraded_attempt_terminal(),
        )
        .await
        .unwrap();
    store
        .mark_terminal_projection_ready(&task, &identity.attempt_id)
        .await
        .unwrap();

    let store_dyn: std::sync::Arc<dyn bridge_core::task_store::TaskStore> = store.clone();
    let snapshot = fold_or_typed_snapshot(&store_dyn, &task).await.unwrap();
    let replay = body_string(terminal_sse_response(&snapshot, None)).await;
    let replay_values = replay
        .lines()
        .filter_map(|line| {
            line.strip_prefix("data: ")
                .or_else(|| line.strip_prefix("data:"))
        })
        .map(|data| serde_json::from_str::<Value>(data).unwrap())
        .collect::<Vec<_>>();
    assert!(
        replay_values
            .iter()
            .any(|value| value["outcome"] == "completed_degraded"),
        "reattach must derive the additive durable outcome: {replay}"
    );
    let node_frame = replay_values
        .iter()
        .find(|value| value["kind"] == "node_finished")
        .expect("reattach includes the selected node");
    assert_eq!(node_frame["terminal_json"], terminal_json);
    assert_eq!(node_frame["policy_trigger_json"], trigger_json);

    let response = router(build_with_task_store(store))
        .oneshot(post_request(
            methods::GET_TASK,
            json!({ "taskId": task.as_str() }),
            "1.0",
        ))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&body_string(response).await).unwrap();
    assert_eq!(
        body["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    let metadata = &body["result"]["task"]["metadata"];
    assert_eq!(
        metadata["a2a-bridge.workflow-outcome"],
        "completed_degraded"
    );
    assert_eq!(metadata["a2a-bridge.policy-trigger"], trigger_json);
    assert_eq!(metadata["a2a-bridge.nodes"][0]["node"], "selected");
    assert_eq!(
        metadata["a2a-bridge.nodes"][0]["terminal_json"],
        terminal_json
    );
}

/// (8a) Terminal task with 2 checkpoints (seqs 1, 2) + terminal_seq 3, no cursor.
/// Expected frames: [(1,"node_finished"),(2,"node_finished"),(2,"snapshot_complete"),(3,"terminal")]
#[tokio::test]
async fn subscribe_terminal_task_no_cursor_yields_snapshot_then_terminal() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t8a").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let node_b = bridge_core::ids::NodeId::parse("node-b").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    // seq 1: node-a finished; seq 2: node-b finished; seq 3: terminal.
    let s1 = store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap();
    let s2 = store
        .put_node_checkpoint_sequenced(&task_id, &node_b, &op, "out-b", true, now, None)
        .await
        .unwrap();
    let s3 = store
        .set_terminal_sequenced(
            &task_id,
            &op,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            now,
        )
        .await
        .unwrap();
    assert_eq!(s1, 1);
    assert_eq!(s2, 2);
    assert_eq!(s3, 3);

    let srv = build_with_task_store(store);
    let resp = router(srv)
        .oneshot(post_request(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "id": "t8a" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let frames = collect_sse_frames(resp).await;
    assert_eq!(
        frames,
        vec![
            (1, "node_finished".to_string()),
            (2, "node_finished".to_string()),
            (2, "snapshot_complete".to_string()),
            (3, "terminal".to_string()),
        ],
        "expected ordered snapshot+terminal frames: {frames:?}"
    );
}
#[tokio::test]
async fn terminal_reattach_waits_for_summary_marker_before_projection() {
    let store = Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let locator = bridge_core::task_store::TaskAttemptLocator {
        identity: identity.clone(),
        telemetry_unavailable: None,
    };
    store
        .create_with_attempt_locator(&working_record(task.as_str()), &locator)
        .await
        .unwrap();
    let operation = operation_id_for_task(&task);
    let terminal_seq = store
        .set_terminal_sequenced(
            &task,
            &operation,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            crate::workflow_sink::now_ms(),
        )
        .await
        .unwrap();
    assert_eq!(terminal_seq, 1);

    let server = build_with_task_store(store.clone());
    let hub = insert_hub(&server, &task).await;
    let response = call_subscribe(&server, task.as_str(), None).await;
    let mut body = tokio::spawn(async move { collect_sse_wire_tuples(response).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut body)
            .await
            .is_err(),
        "primary terminal state must not finish the stream before summary finalization"
    );
    assert!(!hub.terminal_published());

    store
        .mark_attempt_telemetry_unavailable(
            &task,
            &identity.attempt_id,
            bridge_core::workflow_history::LedgerUnavailableReason::Io,
        )
        .await
        .unwrap();
    hub.publish(crate::reattach::WorkflowProgressFrame {
        v: 1,
        seq: terminal_seq.saturating_sub(1),
        phase: crate::reattach::Phase::Live,
        kind: crate::reattach::FrameKind::TelemetryUnavailable {
            reason: bridge_core::workflow_history::LedgerUnavailableReason::Io,
        },
    });
    hub.publish(crate::reattach::WorkflowProgressFrame {
        v: 1,
        seq: terminal_seq,
        phase: crate::reattach::Phase::Live,
        kind: crate::reattach::FrameKind::Terminal {
            outcome: crate::reattach::TerminalOutcome::Completed,
            output: "done".into(),
        },
    });
    assert!(hub.terminal_published());

    let frames = tokio::time::timeout(std::time::Duration::from_secs(1), body)
        .await
        .expect("finalized terminal closes the response")
        .unwrap();
    assert_eq!(
        frames,
        vec![
            (
                None,
                1,
                "attempt_locator".to_string(),
                "snapshot".to_string(),
            ),
            (
                Some("0".to_string()),
                0,
                "snapshot_complete".to_string(),
                "snapshot".to_string(),
            ),
            (
                None,
                0,
                "telemetry_unavailable".to_string(),
                "live".to_string(),
            ),
            (
                Some("1".to_string()),
                1,
                "terminal".to_string(),
                "live".to_string(),
            ),
        ]
    );
}

#[tokio::test]
async fn telemetry_marker_n_precedes_terminal_n_plus_one_on_reconnect() {
    let store = Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let task = bridge_core::ids::TaskId::parse(identity.execution_id.as_str()).unwrap();
    let locator = bridge_core::task_store::TaskAttemptLocator {
        identity: identity.clone(),
        telemetry_unavailable: Some(bridge_core::workflow_history::LedgerUnavailableReason::Io),
    };
    store
        .create_with_attempt_locator(&working_record(task.as_str()), &locator)
        .await
        .unwrap();
    let operation = operation_id_for_task(&task);
    let before_terminal = store
        .record_node_started(
            &task,
            &bridge_core::ids::NodeId::parse("before-terminal").unwrap(),
            &operation,
            crate::workflow_sink::now_ms(),
        )
        .await
        .unwrap();
    assert_eq!(before_terminal, 1);
    let mut terminal = recovery_terminal();
    terminal.outcome = "completed".into();
    terminal.terminal_reason = "owner_finalized".into();
    terminal.degraded = false;

    let terminal_seq = store
        .set_terminal_sequenced_pending(
            &task,
            &operation,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            crate::workflow_sink::now_ms(),
            &identity.attempt_id,
            &terminal,
        )
        .await
        .unwrap();
    assert_eq!(terminal_seq, 3);
    store
        .mark_terminal_projection_ready(&task, &identity.attempt_id)
        .await
        .unwrap();

    let response = router(build_with_task_store(store))
        .oneshot(post_request_with_cursor(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "id": task.as_str() }),
            "1.0",
            2,
        ))
        .await
        .unwrap();
    let frames = collect_sse_wire_tuples(response).await;
    assert_eq!(
        frames,
        vec![
            (
                None,
                2,
                "attempt_locator".to_string(),
                "snapshot".to_string(),
            ),
            (
                None,
                2,
                "telemetry_unavailable".to_string(),
                "snapshot".to_string(),
            ),
            (
                Some("2".to_string()),
                2,
                "snapshot_complete".to_string(),
                "snapshot".to_string(),
            ),
            (
                Some("3".to_string()),
                3,
                "terminal".to_string(),
                "live".to_string(),
            ),
        ]
    );
}

/// (8b) Same terminal task, cursor=1 → only frames with seq > 1 are emitted.
/// Expected: [(2,"node_finished"),(2,"snapshot_complete"),(3,"terminal")]
#[tokio::test]
async fn subscribe_terminal_task_cursor_1_filters_seq_gt_1() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t8b").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let node_b = bridge_core::ids::NodeId::parse("node-b").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap(); // seq=1
    store
        .put_node_checkpoint_sequenced(&task_id, &node_b, &op, "out-b", true, now, None)
        .await
        .unwrap(); // seq=2
    store
        .set_terminal_sequenced(
            &task_id,
            &op,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            now,
        )
        .await
        .unwrap(); // seq=3

    let srv = build_with_task_store(store);
    let resp = router(srv)
        .oneshot(post_request_with_cursor(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "id": "t8b" }),
            "1.0",
            1, // cursor: Last-Event-ID = 1 → only seq > 1
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let frames = collect_sse_frames(resp).await;
    assert_eq!(
        frames,
        vec![
            (2, "node_finished".to_string()),
            (2, "snapshot_complete".to_string()),
            (3, "terminal".to_string()),
        ],
        "cursor=1 should filter out seq=1 frame: {frames:?}"
    );
}

/// (8c) I2 NULL-seq: terminal task whose checkpoint was written via legacy
/// `put_node_checkpoint` (seq=0) and terminal via legacy `set_terminal` (terminal_seq=None).
/// No cursor → the (0,"node_finished") IS delivered AND a terminal frame is still emitted.
#[tokio::test]
async fn subscribe_terminal_task_legacy_null_seq_delivers_seq0_and_terminal() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t8c").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let now = crate::workflow_sink::now_ms();
    // Legacy put_node_checkpoint writes seq=0 (stored as 0 in the CheckpointValue).
    store
        .put_node_checkpoint(&task_id, &node_a, "out-a", true, now)
        .await
        .unwrap();
    // Legacy set_terminal: terminal_seq=None (not stored in terminal_seqs).
    store
        .set_terminal(
            &task_id,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            now,
        )
        .await
        .unwrap();

    let srv = build_with_task_store(store);
    let resp = router(srv)
        .oneshot(post_request(
            methods::SUBSCRIBE_TO_TASK,
            json!({ "id": "t8c" }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let frames = collect_sse_frames(resp).await;
    // seq=0 node_finished MUST be delivered (cursor absent → pass everything incl seq 0)
    // terminal_seq=None → always emit terminal (seq=0 for the terminal frame since terminal_seq is None).
    assert_eq!(
        frames,
        vec![
            (0, "node_finished".to_string()),
            (0, "snapshot_complete".to_string()),
            (0, "terminal".to_string()),
        ],
        "NULL-seq legacy task: seq0 node_finished AND terminal must be delivered: {frames:?}"
    );
}

/// Confirm SendStreamingMessage STILL routes to stream_message (produces SSE,
/// not a JSON-RPC error). This verifies the dispatch split did not break the
/// existing streaming path.
#[tokio::test]
async fn send_streaming_message_still_routes_to_stream_message() {
    let srv = build(FakeBackend::new(), Arc::new(AlwaysGrant));
    let resp = router(srv)
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({ "message": { "text": "ping" } }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "SendStreamingMessage must still produce SSE: {content_type}"
    );
    let body = body_string(resp).await;
    assert!(
        body.contains("PONG"),
        "SendStreamingMessage must still route to stream_message and get PONG: {body}"
    );
}

// ---- Task 9: working-state flow (subscribe-first + cut_seq dedup + live-tail) ----

/// Build a live `NodeFinished` frame for a hub publish at the given seq.
fn live_node_finished(seq: i64, node: &str) -> crate::reattach::WorkflowProgressFrame {
    crate::reattach::WorkflowProgressFrame {
        v: 1,
        seq,
        phase: crate::reattach::Phase::Live,
        kind: crate::reattach::FrameKind::NodeFinished {
            node: node.to_string(),
            ok: true,
            output: "live".to_string(),
            usage: None,
            terminal_json: None,
            policy_trigger_json: None,
        },
    }
}

/// Build a live `Terminal` frame for a hub publish at the given seq.
fn live_terminal(seq: i64) -> crate::reattach::WorkflowProgressFrame {
    crate::reattach::WorkflowProgressFrame {
        v: 1,
        seq,
        phase: crate::reattach::Phase::Live,
        kind: crate::reattach::FrameKind::Terminal {
            outcome: crate::reattach::TerminalOutcome::Completed,
            output: "done".to_string(),
        },
    }
}

/// Call the `subscribe_to_task` handler DIRECTLY (not via the router) so the test
/// can publish live frames AFTER the handler returns — the handler subscribes
/// synchronously, so frames published after the call still land in the response
/// stream's buffered receiver.
async fn call_subscribe(srv: &Arc<InboundServer>, task_id: &str, cursor: Option<i64>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(SVC_PARAM_VERSION, "1.0".parse().unwrap());
    if let Some(k) = cursor {
        headers.insert("Last-Event-ID", k.to_string().parse().unwrap());
    }
    subscribe_to_task(srv.clone(), headers, json!(1), json!({ "id": task_id })).await
}

/// Insert a fresh hub for `task` into the server's `progress_hubs` and return it
/// so the test can publish live frames to the same hub the handler subscribes to.
async fn insert_hub(
    srv: &Arc<InboundServer>,
    task: &TaskId,
) -> Arc<crate::reattach::TaskProgressHub> {
    let hub = Arc::new(crate::reattach::TaskProgressHub::new());
    srv.progress_hubs()
        .lock()
        .await
        .insert(task.clone(), hub.clone());
    hub
}

/// (9a) In-flight: snapshot checkpoints (seqs 1,2), then live NodeFinished(3) +
/// Terminal(4). Expected ordered vector with NO dup of 1,2 in the live tail, NO gap.
#[tokio::test]
async fn subscribe_working_in_flight_snapshot_then_live_tail() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t9a").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let node_b = bridge_core::ids::NodeId::parse("node-b").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    // Durable snapshot: seqs 1,2 are finished checkpoints (task stays Working).
    let s1 = store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap();
    let s2 = store
        .put_node_checkpoint_sequenced(&task_id, &node_b, &op, "out-b", true, now, None)
        .await
        .unwrap();
    assert_eq!((s1, s2), (1, 2));

    let srv = build_with_task_store(store);
    let hub = insert_hub(&srv, &task_id).await;

    // Subscribe synchronously (the handler subscribes before returning).
    let resp = call_subscribe(&srv, "t9a", None).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Now publish the live tail (buffers in the response stream's receiver).
    hub.publish(live_node_finished(3, "node-c"));
    hub.publish(live_terminal(4));

    let frames = collect_sse_frames(resp).await;
    assert_eq!(
        frames,
        vec![
            (1, "node_finished".to_string()),
            (2, "node_finished".to_string()),
            (2, "snapshot_complete".to_string()),
            (3, "node_finished".to_string()),
            (4, "terminal".to_string()),
        ],
        "in-flight: snapshot then live tail, no dup/gap: {frames:?}"
    );
}

#[tokio::test]
async fn served_selection_survives_live_reconnect_terminal_and_cursors() {
    use crate::workflow_sink::WorkflowSink;
    use bridge_core::domain::{EffectiveConfig, Effort};
    async fn values(response: Response) -> Vec<Value> {
        sse_data_payloads(&body_string(response).await)
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }
    let store = Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task = seed_task_record(&store, "selection-replay").await;
    let srv = build_with_task_store(store.clone());
    let hub = insert_hub(&srv, &task).await;
    let live = durable_workflow_a2a_sse_response(&srv, &task, json!(1)).await;
    let mut sink =
        crate::workflow_sink::DetachedProgressSink::new(store.clone(), task.clone(), hub.clone());
    let selections =
        ["opencode-go/kimi-k3", "opencode-go/deepseek-v4-pro"].map(|model| EffectiveConfig {
            model: Some(model.into()),
            effort: Some(Effort::High),
            mode: Some("code".into()),
        });
    for (node, selection) in ["a", "b"].into_iter().zip(&selections) {
        sink.node_started_with_selection(node, Some(selection))
            .await
            .unwrap();
    }
    sink.node_started("old").await.unwrap();
    let op = operation_id_for_task(&task);
    let a = bridge_core::ids::NodeId::parse("a").unwrap();
    let b = bridge_core::ids::NodeId::parse("b").unwrap();
    store
        .put_node_checkpoint_sequenced(&task, &a, &op, "a", true, 1, None)
        .await
        .unwrap();
    let reconnect = call_subscribe(&srv, task.as_str(), None).await;
    let cursor = call_subscribe(&srv, task.as_str(), Some(1)).await;
    store
        .put_node_checkpoint_sequenced(&task, &b, &op, "b", true, 1, None)
        .await
        .unwrap();
    sink.terminal(
        bridge_workflow::executor::WorkflowOutcome::Completed,
        "done".into(),
    )
    .await
    .unwrap();
    for response in [
        live,
        durable_workflow_a2a_sse_response(&srv, &task, json!(2)).await,
    ] {
        let statuses: Vec<_> = values(response)
            .await
            .into_iter()
            .filter_map(|value| match serde_json::from_value(value).unwrap() {
                a2a::StreamResponse::StatusUpdate(event) => event.metadata,
                _ => None,
            })
            .collect();
        for (node, selection) in ["a", "b"].into_iter().zip(&selections) {
            let matches: Vec<_> = statuses
                .iter()
                .filter(|m| {
                    m.get("a2a-bridge.node") == Some(&json!(node))
                        && m.contains_key("a2a-bridge.configured-selection")
                })
                .collect();
            assert_eq!(matches.len(), 1);
            assert_eq!(
                matches[0]["a2a-bridge.configured-selection"],
                json!(selection)
            );
        }
    }
    for response in [reconnect, call_subscribe(&srv, task.as_str(), None).await] {
        let frames = values(response).await;
        let starts: Vec<_> = frames
            .iter()
            .filter(|v| v["kind"] == "node_started")
            .collect();
        for (node, selection) in ["a", "b"].into_iter().zip(&selections) {
            let matches: Vec<_> = starts.iter().filter(|v| v["node"] == node).collect();
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0]["selection"], json!(selection));
        }
        for old in starts.iter().filter(|v| v["node"] == "old") {
            assert!(old.get("selection").is_none());
        }
    }
    let filtered = values(cursor).await;
    assert!(!filtered
        .iter()
        .any(|v| v["kind"] == "node_started" && v["node"] == "a"));
    assert_eq!(
        filtered
            .iter()
            .filter(|v| v["kind"] == "node_started" && v["node"] == "b")
            .count(),
        1
    );
    let covered = values(call_subscribe(&srv, task.as_str(), Some(i64::MAX)).await).await;
    assert_eq!(covered.len(), 1);
    assert_eq!(covered[0]["kind"], "snapshot_complete");
}

/// (9a2) A Working task with an IN-PROGRESS node — a `record_node_started` with no
/// matching checkpoint — surfaces as a `node_started` frame in the snapshot. This
/// exercises the `snap.starts → NodeStarted` branch of `snapshot_frames` (terminal
/// tasks clear their starts, so this is the only path that reaches it).
#[tokio::test]
async fn subscribe_working_snapshot_includes_in_progress_start() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t9a2").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let node_x = bridge_core::ids::NodeId::parse("node-x").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    // node-a finished (seq 1); node-x started but NOT finished (seq 2, stays in starts).
    let s1 = store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap();
    let s2 = store
        .record_node_started(&task_id, &node_x, &op, now)
        .await
        .unwrap();
    assert_eq!((s1, s2), (1, 2));

    let srv = build_with_task_store(store);
    let hub = insert_hub(&srv, &task_id).await;
    let resp = call_subscribe(&srv, "t9a2", None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    // Finish the in-flight run so the stream closes.
    hub.publish(live_terminal(3));

    let frames = collect_sse_frames(resp).await;
    assert_eq!(
        frames,
        vec![
            (1, "node_finished".to_string()),
            (2, "node_started".to_string()),
            (2, "snapshot_complete".to_string()),
            (3, "terminal".to_string()),
        ],
        "snapshot must include the in-progress node as node_started: {frames:?}"
    );
}

/// (9b) Two concurrent subscribers each subscribe their own rx; publish the live
/// frames ONCE; both collected bodies equal the full ordered vector.
#[tokio::test]
async fn subscribe_working_two_concurrent_subscribers() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t9b").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap(); // seq 1

    let srv = build_with_task_store(store);
    let hub = insert_hub(&srv, &task_id).await;

    // Two subscribers, each gets its own rx (subscribe-first).
    let resp1 = call_subscribe(&srv, "t9b", None).await;
    let resp2 = call_subscribe(&srv, "t9b", None).await;
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(resp2.status(), StatusCode::OK);

    // Publish the live frames ONCE — broadcast fans out to both receivers.
    hub.publish(live_node_finished(2, "node-b"));
    hub.publish(live_terminal(3));

    let expected = vec![
        (1, "node_finished".to_string()),
        (1, "snapshot_complete".to_string()),
        (2, "node_finished".to_string()),
        (3, "terminal".to_string()),
    ];
    let f1 = collect_sse_frames(resp1).await;
    let f2 = collect_sse_frames(resp2).await;
    assert_eq!(f1, expected, "subscriber 1: {f1:?}");
    assert_eq!(f2, expected, "subscriber 2: {f2:?}");
}

/// (9c) Empty snapshot: Working task, no checkpoints/starts → SnapshotComplete
/// at seq=cut_seq(0), then the live tail, then Terminal.
#[tokio::test]
async fn subscribe_working_empty_snapshot_emits_snapshot_complete_then_live() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t9c").await;

    let srv = build_with_task_store(store);
    let hub = insert_hub(&srv, &task_id).await;

    let resp = call_subscribe(&srv, "t9c", None).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // dedup_floor = max(-1, cut_seq=0) = 0 → live frames must have seq > 0.
    hub.publish(live_node_finished(1, "node-a"));
    hub.publish(live_terminal(2));

    let frames = collect_sse_frames(resp).await;
    assert_eq!(
        frames,
        vec![
            (0, "snapshot_complete".to_string()),
            (1, "node_finished".to_string()),
            (2, "terminal".to_string()),
        ],
        "empty snapshot: snapshot_complete(cut_seq) then live tail: {frames:?}"
    );
}

/// (9d) Cursor >= cut_seq on a TERMINAL task → SnapshotComplete then immediate
/// close (no hang). The terminal branch with a high cursor must not block.
#[tokio::test]
async fn subscribe_terminal_high_cursor_snapshot_complete_then_close() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t9d").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap(); // seq 1
    let ts = store
        .set_terminal_sequenced(
            &task_id,
            &op,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            now,
        )
        .await
        .unwrap(); // seq 2 (terminal_seq)
    assert_eq!(ts, 2);

    let srv = build_with_task_store(store);
    // No hub needed (terminal branch). cursor=5 >= cut_seq=2 and >= terminal_seq=2.
    let resp = call_subscribe(&srv, "t9d", Some(5)).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Must NOT hang: collect returns. All snapshot frames are filtered by the
    // high cursor, the terminal frame is suppressed (cursor >= terminal_seq),
    // leaving only SnapshotComplete (its seq = cut_seq when no frames pass).
    let frames = collect_sse_frames(resp).await;
    assert_eq!(
        frames,
        vec![(2, "snapshot_complete".to_string())],
        "high cursor terminal: snapshot_complete only, no hang: {frames:?}"
    );
}

/// (9e) I5 terminal-during-snapshot: insert the hub, write snapshot checkpoints,
/// THEN set the task terminal, THEN call the handler. `get` returns the terminal
/// rec → the terminal branch runs. Assertion: a Terminal frame IS delivered and
/// the stream closes (never hangs / closes-without-terminal).
#[tokio::test]
async fn subscribe_terminal_during_snapshot_delivers_terminal() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t9e").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    let srv = build_with_task_store(store.clone());
    // Insert the hub (as a live runner would), then write a snapshot checkpoint.
    let hub = insert_hub(&srv, &task_id).await;
    let checkpoint_seq = store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap();
    assert_eq!(checkpoint_seq, 1);
    // The task finishes (terminal written) BEFORE the handler is called.
    let ts = store
        .set_terminal_sequenced(
            &task_id,
            &op,
            bridge_core::task_store::TaskRecordStatus::Completed,
            Some("done"),
            None,
            now,
        )
        .await
        .unwrap();
    assert_eq!(ts, 2);
    // A real runner publishes Terminal only after summary/marker finalization.
    // Publishing before subscribe sets the hub latch; the durable snapshot
    // then provides the finite replay even though broadcast has no backlog.
    hub.publish(live_terminal(ts));

    let resp = call_subscribe(&srv, "t9e", None).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let frames = collect_sse_frames(resp).await;
    // Must terminate with a Terminal frame (never hang / close without terminal).
    assert_eq!(
        frames.last(),
        Some(&(ts, "terminal".to_string())),
        "terminal-during-snapshot must end with a Terminal frame: {frames:?}"
    );
}

/// (9f) I7 broadcast-lag: subscribe, then publish MORE than the channel capacity
/// (300 > 256) to force the receiver to lag → the body ends with a retryable
/// `event: error` SSE event, then closes. A fresh re-subscribe with the last-seen
/// cursor still yields a coherent snapshot.
#[tokio::test]
async fn subscribe_working_broadcast_lag_yields_retryable_error_then_close() {
    let store = std::sync::Arc::new(bridge_core::task_store::MemoryTaskStore::new());
    let task_id = seed_task_record(&store, "t9f").await;
    let node_a = bridge_core::ids::NodeId::parse("node-a").unwrap();
    let op = operation_id_for_task(&task_id);
    let now = crate::workflow_sink::now_ms();
    store
        .put_node_checkpoint_sequenced(&task_id, &node_a, &op, "out-a", true, now, None)
        .await
        .unwrap(); // seq 1

    let srv = build_with_task_store(store.clone());
    let hub = insert_hub(&srv, &task_id).await;

    let resp = call_subscribe(&srv, "t9f", None).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Publish 300 frames BEFORE the stream is drained → the receiver (cap 256)
    // overflows → RecvError::Lagged on the first live recv.
    for s in 2..302 {
        hub.publish(live_node_finished(s, "node-x"));
    }

    // Collect the raw body and assert the retryable error event closes the stream.
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(
        body.contains("event: error") || body.contains("event:error"),
        "lag must emit an SSE error event: {body}"
    );
    assert!(
        body.contains("retryable") && body.contains("lagged"),
        "lag error event must carry retryable/lagged: {body}"
    );

    // A fresh re-subscribe with the last-seen cursor re-snapshots coherently.
    // (The durable snapshot makes reconnect lossless — the snapshot still
    // reports the Working task and its checkpoint.)
    let snap = store.progress_snapshot(&task_id).await.unwrap();
    assert_eq!(
        snap.status,
        bridge_core::task_store::TaskRecordStatus::Working
    );
    let hub2 = insert_hub(&srv, &task_id).await;
    let resp2 = call_subscribe(&srv, "t9f", Some(1)).await;
    assert_eq!(resp2.status(), StatusCode::OK);
    hub2.publish(live_terminal(2));
    let frames2 = collect_sse_frames(resp2).await;
    // cursor=1 filters the seq-1 checkpoint; snapshot_complete seq = cut_seq (1),
    // then the live terminal.
    assert_eq!(
        frames2,
        vec![
            (1, "snapshot_complete".to_string()),
            (2, "terminal".to_string()),
        ],
        "re-subscribe after lag must re-snapshot coherently: {frames2:?}"
    );
}

#[tokio::test]
async fn sse_disconnect_observes_fatal_error_behind_more_than_two_buffered_events() {
    // Issue #230 part 1 (uncapped path): queue >2 usage events, >2 text chunks, or
    // a single large text update expanding to >64 translated chunks followed by a
    // fatal ACP error; close the receiver while the stream is already opened, and
    // assert both a Failed turn outcome and expiry of that exact warm session —
    // plus pending-provider and empty-text-burst controls that cancel cleanly.
    #[derive(Clone, Copy)]
    enum Mode {
        UsageBurstFatal,
        ChunkBurstFatal,
        LargeTextExpansionFatal,
        PendingControl,
        EmptyTextBurstControl,
        EmptyTextBurstFirstOutputControl,
    }
    struct BufferedBackend {
        mode: Mode,
        stream_ready: Arc<tokio::sync::Notify>,
        gate: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        empty_polls: Arc<AtomicUsize>,
        released: Arc<std::sync::Mutex<Vec<SessionId>>>,
    }
    #[async_trait::async_trait]
    impl AgentBackend for BufferedBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let gate = self.gate.lock().unwrap().take();
            let stream_ready = self.stream_ready.clone();
            let mode = self.mode;
            let empty_polls = self.empty_polls.clone();
            let fatal = BridgeError::agent_failure(
                serde_json::from_value(json!({
                    "schema_version": 1,
                    "failed_phase": "prompt_stream",
                    "class": "protocol",
                    "disposition": "fatal",
                    "code": "acp.protocol",
                    "summary": "fatal ACP result behind buffered events",
                    "stderr_observed": false,
                    "stderr_line_count": 0,
                    "prompt_may_have_been_accepted": true
                }))
                .unwrap(),
            );
            let usage = |used| {
                Ok(Update::Usage(UsageSnapshot {
                    used: Some(used),
                    size: Some(100),
                    cost: None,
                    terminal: None,
                    at_ms: used as i64,
                }))
            };
            // Gate the returned stream (after `prompt()` opens and marks prompt ownership)
            // so the test is scheduler-independent even on multi-threaded runtimes.
            if matches!(mode, Mode::EmptyTextBurstFirstOutputControl) {
                let gated = futures::stream::once(async move {
                    stream_ready.notify_one();
                    if let Some(gate) = gate {
                        let _ = gate.await;
                    }
                    empty_polls.fetch_add(1, Ordering::SeqCst);
                    Ok(Update::Text(String::new()))
                });
                let empty_polls_tail = self.empty_polls.clone();
                let rest = futures::stream::iter((0..255).map(move |_| {
                    empty_polls_tail.fetch_add(1, Ordering::SeqCst);
                    Ok(Update::Text(String::new()))
                }));
                return Ok(Box::pin(futures::StreamExt::chain(
                    futures::StreamExt::chain(gated, rest),
                    futures::stream::pending(),
                )));
            }
            let head = futures::stream::once(async move {
                stream_ready.notify_one();
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                usage(1)
            });
            let tail: BackendStream = match mode {
                Mode::UsageBurstFatal => Box::pin(futures::stream::iter(vec![
                    usage(2),
                    usage(3),
                    usage(4),
                    Err(fatal),
                ])),
                Mode::ChunkBurstFatal => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("a".repeat(1200))),
                    Ok(Update::Text("b".repeat(1200))),
                    Ok(Update::Text("c".repeat(1200))),
                    Ok(Update::Text("d".repeat(100))),
                    Err(fatal),
                ])),
                Mode::LargeTextExpansionFatal => Box::pin(futures::stream::iter(vec![
                    Ok(Update::Text("x".repeat(
                        1200 * (bridge_core::translator::MAX_POST_DISCONNECT_READY_UPDATES + 6),
                    ))),
                    Err(fatal),
                ])),
                Mode::PendingControl => Box::pin(futures::StreamExt::chain(
                    futures::stream::iter(vec![usage(2), usage(3)]),
                    futures::stream::pending(),
                )),
                Mode::EmptyTextBurstControl => Box::pin(futures::StreamExt::chain(
                    futures::stream::iter((0..256).map(move |_| {
                        empty_polls.fetch_add(1, Ordering::SeqCst);
                        Ok(Update::Text(String::new()))
                    })),
                    futures::stream::pending(),
                )),
                Mode::EmptyTextBurstFirstOutputControl => unreachable!(),
            };
            Ok(Box::pin(futures::StreamExt::chain(head, tail)))
        }
        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        async fn release_session(&self, session: &SessionId) {
            self.released.lock().unwrap().push(session.clone());
        }
        fn resource_flight_v1(
            &self,
        ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
            Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
        }
    }

    for mode in [
        Mode::UsageBurstFatal,
        Mode::ChunkBurstFatal,
        Mode::LargeTextExpansionFatal,
        Mode::PendingControl,
        Mode::EmptyTextBurstControl,
        Mode::EmptyTextBurstFirstOutputControl,
    ] {
        let observer = Arc::new(RecordingObserver::default());
        let (release_stream, gate) = tokio::sync::oneshot::channel();
        let stream_ready = Arc::new(tokio::sync::Notify::new());
        let empty_polls = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(std::sync::Mutex::new(Vec::new()));
        let backend = Arc::new(BufferedBackend {
            mode,
            stream_ready: stream_ready.clone(),
            gate: std::sync::Mutex::new(Some(gate)),
            empty_polls: empty_polls.clone(),
            released: released.clone(),
        });
        let srv = build_with_observer(
            backend,
            Arc::new(AlwaysGrant),
            observer.clone() as Arc<dyn bridge_core::ports::Observer>,
        );
        let ctx = ContextId::parse("ctx-230").unwrap();
        let resp = router(srv.clone())
            .oneshot(post_request(
                methods::SEND_STREAMING_MESSAGE,
                json!({
                    "taskId": "task-230",
                    "message": { "text": "go", "contextId": ctx.as_str() }
                }),
                "1.0",
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        stream_ready.notified().await;
        let expected_session = srv
            .store
            .session_for(&TaskId::parse("task-230").unwrap())
            .await
            .unwrap()
            .expect("dispatched warm turn records session mapping");

        // Release the queued stream items first so the initial item + tail are ready,
        // then close the SSE receiver immediately. For `EmptyTextBurstFirstOutputControl`,
        // close the receiver FIRST so the empty-text burst arrives as the very first output
        // while the receiver is already closed (before `spawn_local_producer` ever sees an event).
        if matches!(mode, Mode::EmptyTextBurstFirstOutputControl) {
            drop(resp);
            let _ = release_stream.send(());
        } else {
            let _ = release_stream.send(());
            drop(resp);
        }

        wait_until(|| {
            observer
                .snapshot()
                .iter()
                .any(|e| matches!(e, RecordedObsEvent::Finish { .. }))
        })
        .await;

        let finish = observer
            .snapshot()
            .into_iter()
            .find_map(|e| match e {
                RecordedObsEvent::Finish { outcome, .. } => Some(outcome),
                _ => None,
            })
            .expect("TurnFinished recorded");
        match mode {
            Mode::UsageBurstFatal | Mode::ChunkBurstFatal | Mode::LargeTextExpansionFatal => {
                assert!(
                    matches!(finish, bridge_core::ports::TurnOutcome::Failed(_)),
                    "buffered fatal error must yield Failed outcome, got {finish:?}"
                );
                wait_until(|| released.lock().unwrap().contains(&expected_session)).await;
                assert!(
                    srv.coordinator()
                        .session_manager
                        .status(&ctx)
                        .await
                        .is_none(),
                    "exact warm session {expected_session:?} must expire on fatal error"
                );
            }
            Mode::PendingControl
            | Mode::EmptyTextBurstControl
            | Mode::EmptyTextBurstFirstOutputControl => {
                assert!(
                    matches!(finish, bridge_core::ports::TurnOutcome::Canceled),
                    "pending/runaway control must yield Canceled outcome, got {finish:?}"
                );
                if matches!(
                    mode,
                    Mode::EmptyTextBurstControl | Mode::EmptyTextBurstFirstOutputControl
                ) {
                    let polled = empty_polls.load(Ordering::SeqCst);
                    assert!(
                            polled
                                <= 1 + bridge_core::translator::MAX_POST_DISCONNECT_READY_UPDATES,
                            "empty-text burst must stay within raw post-disconnect budget (polled {polled})"
                        );
                }
                let mut idle = false;
                for _ in 0..200 {
                    if srv
                        .coordinator()
                        .session_manager
                        .status(&ctx)
                        .await
                        .is_some_and(|s| s.state == "idle")
                    {
                        idle = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                assert!(
                    idle,
                    "pending/runaway control disconnect must leave warm session idle"
                );
                assert!(
                    released.lock().unwrap().is_empty(),
                    "pending/runaway control disconnect must not expire the session"
                );
            }
        }
    }
}

#[tokio::test]
async fn stream_message_preparation_failure_persists_no_task_session_mapping() {
    // Issue #230 part 2: when dispatch preparation fails in `stream_message`
    // (either in `accounted_local_dispatch` or in `preparation`, e.g. governed
    // fan-out refusal), `srv.store.session_for(&task)` must remain None.
    let store: Arc<dyn SessionStore> = Arc::new(FakeStore::default());
    let registry = CountingRegistry::new(
        "a",
        vec![(bare_entry("a"), FakeBackend::new() as Arc<dyn AgentBackend>)],
    );
    let srv = build_registry_store(registry, store.clone(), "a");

    // Warm-context SSE request targeting an unknown agent fails in `accounted_local_dispatch`.
    let resp = router(srv.clone())
        .oneshot(post_request(
            methods::SEND_STREAMING_MESSAGE,
            json!({
                "taskId": "task-230-prep-fail",
                "message": {
                    "text": "go",
                    "contextId": "ctx-230-prep-fail",
                    "metadata": { "a2a-bridge.agent": "no-such-agent" }
                }
            }),
            "1.0",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(
        body.contains("TASK_STATE_FAILED"),
        "unknown agent must emit terminal failed SSE frame: {body}"
    );
    let task = TaskId::parse("task-230-prep-fail").unwrap();
    assert_eq!(
        store.session_for(&task).await.unwrap(),
        None,
        "failed stream_message dispatch must not persist a task->session mapping"
    );
}
