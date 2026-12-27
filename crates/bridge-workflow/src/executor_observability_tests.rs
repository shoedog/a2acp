use super::*;
use crate::executor::tests::{FakeRegistry, Rec as PromptRec};
use crate::graph::{RetryPolicy, WorkflowGraph, WorkflowNode};
use bridge_core::domain::Part;
use bridge_core::error::BridgeError;
use bridge_core::harvest::NoopHarvestAuditStore;
use bridge_core::ids::{AgentId, SessionId};
use bridge_core::orch::UsageSnapshot;
use bridge_core::ports::{
    AgentBackend, AgentRegistry, BackendStream, FailureClass, Lease, ObsEvent, Observer, Resolved,
    TurnOutcome, Update,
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
            ObsEvent::NodeFinished { outcome, .. } => DetailedEvt::NodeFinished((*outcome).clone()),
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
            ObsEvent::UsageFinalized { usage, fin, .. } if *fin == UsageFinalization::TurnFinal => {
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
    fn make(&self, _node: &bridge_core::ids::NodeId) -> Arc<dyn bridge_core::ports::RichEventSink> {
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
