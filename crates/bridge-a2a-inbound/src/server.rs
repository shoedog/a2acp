// server.rs — the A2A v1 inbound HTTP/JSON-RPC server (spec §5.1/§5.3, Task 13).
//
// `InboundServer` wires the bridge pipeline behind an axum router:
//
//   inbound JSON-RPC request
//     -> AuthMiddleware.authorize        (reject -> JSON-RPC error, pipeline NOT run)
//     -> assert_supported_version(hdr)   (unknown A2A-Version -> JSON-RPC error)
//     -> RouteDecision.route             (pick the backend agent)
//     -> Translator.run(backend, ...)    (drive the AgentBackend, anti-corruption)
//     -> events streamed back            (SSE for streaming; collected for unary)
//
// The streaming method forwards translated events in order and appends a
// terminal status frame on clean completion. The Artifact is the final output
// frame before that terminal StatusUpdate.
//
// We hand-roll the server on axum 0.7 rather than adopting `a2a-server-lf`
// (see docs/adr/0003-a2a-sdk.md): that crate requires axum 0.8 and inverts
// control through its own task store / executor traits, which fights our
// auth->route->translate pipeline. axum 0.7 is already proven in this workspace.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::sse::{Event as SseEvent, KeepAlive, Sse},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::{Stream, StreamExt};
use serde_json::{json, Value};

use a2a::{methods, SVC_PARAM_VERSION};
use bridge_core::attestation::{
    append_attestation_contract_to_last_part, generate_turn_id,
    prefix_attestation_request_for_capability, HarvestSanitizationMode,
};
use bridge_core::domain::{
    effective_config, AgentOverride, AuthContext, InboundRequest, Part, PeerTaskId, RouteTarget,
    SessionSpec, TaskMeta,
};
use bridge_core::error::{A2aDisposition, BridgeError, ForkRefusal};
#[cfg(test)]
use bridge_core::ids::OperationId;
use bridge_core::ids::{AgentId, BatchId, ContextId, SessionId, TaskId};
use bridge_core::permission::{PermissionRegistry, TurnMeta};
use bridge_core::ports::{
    AgentBackend, AgentRegistry, AuthMiddleware, DelegationPort, DiagnosticObserver, Lease,
    PolicyEngine, RouteDecision, SessionStore,
};
use bridge_core::task_store::BatchItem;
use bridge_core::translator::{Event, EventKind, TaskOutcome, Translator};
use bridge_core::turn_liveness::{TurnLivenessBoard, TurnLivenessRequestV1};
use bridge_core::SessionCwd;
#[cfg(test)]
use bridge_workflow::executor::{
    NodeTurn, NodeTurnCleanup, NodeTurnExit, WorkflowDiagnosticContext, WorkflowNodeDispatcher,
    WorkflowRunContext,
};
#[cfg(test)]
use bridge_workflow::graph::WorkflowNode;

use bridge_coordinator::coordinator::StatusDto;
use bridge_coordinator::dispatch::{
    BindingGuard, ColdBindingLease, LocalDispatch, TaskBinding, WarmCompletionExit,
    WarmCompletionGuard,
};
use bridge_coordinator::params::{
    validate_cwd_str, InjectParams, PermitParams, RequestLivenessParams,
};
use bridge_coordinator::turn_parts::assemble_turn_parts;
use bridge_coordinator::{BatchDeps, BatchRuntime};

use crate::card::{agent_card, assert_supported_version, A2A_PINNED_VERSION};
use crate::fanout::{self, Source};
use crate::sse::event_to_sse;

/// JSON-RPC 2.0 error code for an invalid request / rejected pipeline gate.
const JSONRPC_INVALID_REQUEST: i32 = -32600;
/// JSON-RPC 2.0 error code for an unknown method.
const JSONRPC_METHOD_NOT_FOUND: i32 = -32601;
/// JSON-RPC 2.0 error code for invalid params.
const JSONRPC_INVALID_PARAMS: i32 = -32602;
/// JSON-RPC 2.0 internal error.
const JSONRPC_INTERNAL: i32 = -32603;
const DIRECT_DIAGNOSTIC_CAPACITY: usize = 64;

fn direct_diagnostic_observer() -> Arc<dyn DiagnosticObserver> {
    Arc::new(
        bridge_core::diagnostics::InMemoryDiagnosticObserver::new(DIRECT_DIAGNOSTIC_CAPACITY)
            .expect("direct diagnostic capacity is nonzero"),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceHttpConfig {
    pub enabled: bool,
    pub journal_max_bytes: usize,
    pub journal_max_events: usize,
    pub artifact_max_bytes: usize,
    pub max_task_turns: usize,
}

impl Default for TraceHttpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            journal_max_bytes: 16_777_216,
            journal_max_events: 100_000,
            artifact_max_bytes: 4_194_304,
            max_task_turns: 512,
        }
    }
}

/// The inbound A2A server. A thin adapter over the ONE [`Coordinator`], which owns
/// all turn-lifecycle STATE (registry / policy / stores / session-manager / workflow
/// maps / batch). This struct keeps only the ADAPTER-resident wire state (route/auth/
/// base_url/delegation/label/cancelled-peers/model-catalog + the `Option<String>`
/// cwd-gate root) and a mandatory `Arc<Coordinator>`; every handler reads shared
/// state through the private forwarders (`registry()`, `session_manager()`, …), which
/// borrow the Coordinator's owned instances. Cheap to clone via `Arc`.
///
/// [`Coordinator`]: bridge_coordinator::Coordinator
pub struct InboundServer {
    store: Arc<dyn SessionStore>,
    route: Arc<dyn RouteDecision>,
    auth: Arc<dyn AuthMiddleware>,
    base_url: String,
    delegation: Arc<dyn DelegationPort>,
    /// Wire-observable label for the LOCAL backend's fan-out source (e.g. `"kiro"`,
    /// `"codex"`). Fed from `[agent] name` so a non-Kiro agent isn't mislabeled in
    /// fan-out artifacts. Used by [`local_kiro_source`] for the local `Source` id.
    local_source_label: String,
    /// Single-cancel guard: the set of local task ids whose upstream peer
    /// `CancelTask` has already been POSTed. An inbound `CancelTask` (the
    /// `cancel_task()` handler) and the streaming cancel supervisor both race to
    /// cancel an active delegated peer; this set ensures whichever wins the race
    /// POSTs exactly once and the other skips. Both `cancel` paths must remain —
    /// the handler covers the stream/supervisor already having ended, the
    /// supervisor covers disconnect/latch during the stream — so this is a GUARD,
    /// not a removed path.
    cancelled_peers: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    warm_tasks: bridge_coordinator::dispatch::WarmTaskBindings,
    pending_cold: Arc<std::sync::Mutex<HashMap<TaskId, PendingCold>>>,
    fallback_cancels:
        Arc<std::sync::Mutex<HashMap<TaskId, Arc<bridge_coordinator::dispatch::ColdAbortControl>>>>,
    /// Global root path that gates which per-request session cwds are permitted
    /// (session_cwd increment). `None` → no global root restriction.
    /// Wired from `allowed_cwd_root` in the top-level config via
    /// [`InboundServer::with_allowed_cwd_root`]. KEEP field (#10 slice 7): the wire
    /// cwd-gate stays adapter-resident; the Coordinator carries its own root.
    pub allowed_cwd_root: Option<String>,
    /// Live per-agent model catalog (advertise-models). Probed host-side at `serve` startup and on
    /// `SIGHUP`; [`serve_card`] reads it lock-free via `ArcSwap` so the card path never probes. Default
    /// empty → the card omits the `agent-models` extension (same as a fully-failed probe). Wired from
    /// `main`'s startup probe via [`InboundServer::with_model_catalog`].
    pub model_catalog: Arc<arc_swap::ArcSwap<bridge_core::catalog::ModelCatalog>>,
    /// Optional endpoint used by `GET /metrics` for Prometheus exposition.
    metrics_endpoint: Option<bridge_observ::MetricsEndpoint>,
    trace_config: TraceHttpConfig,
    /// #10: the ONE `Coordinator` that owns turn-lifecycle STATE. MANDATORY (slice 7):
    /// A2A is a co-equal adapter over the SAME state instances the CLI/MCP surfaces
    /// use. Every shared-state read routes through the forwarders below, which borrow
    /// the Coordinator's owned fields — so a mutation on any surface is visible to all.
    coordinator: Arc<bridge_coordinator::Coordinator>,
    /// The process's heartbeat board, shared with every agent's backend (`AcpConfig`), which
    /// registers its in-flight turns on it. Read by the bridge-private `TaskLiveness` RPC.
    liveness_board: Arc<TurnLivenessBoard>,
    /// Graceful admission drain gate shared with `POST /admin/drain` and `serve`'s shutdown loop.
    drain: Arc<crate::drain::DrainController>,
    /// Dedicated admin bearer token policy (configured via `[server] admin_token_env`).
    admin_token: AdminTokenPolicy,
}

#[derive(Clone, Debug, Default)]
enum AdminTokenPolicy {
    /// No dedicated admin token configured; fall back to `self.auth`.
    #[default]
    None,
    /// Dedicated token configured and non-empty; require constant-time bearer match.
    Required(String),
    /// Dedicated token was explicitly configured as empty/invalid; deny all admin requests.
    DenyAll,
}

impl InboundServer {
    /// Construct the A2A adapter over the ONE `Coordinator` (#10 slice 7). The
    /// Coordinator owns all turn-lifecycle STATE (registry/policy/stores/session-
    /// manager/workflow maps/batch); this constructor takes only the adapter-resident
    /// wire ports. `store` is the Coordinator's SAME session store (D1 instance-share),
    /// so a mutation on any surface is visible to all.
    ///
    /// Build the `Coordinator` FIRST, then call this. `allowed_cwd_root`/`model_catalog`
    /// default here and are set via the retained [`InboundServer::with_allowed_cwd_root`]
    /// / [`InboundServer::with_model_catalog`] builders.
    #[allow(clippy::too_many_arguments)]
    pub fn from_coordinator(
        coordinator: Arc<bridge_coordinator::Coordinator>,
        route: Arc<dyn RouteDecision>,
        auth: Arc<dyn AuthMiddleware>,
        base_url: impl Into<String>,
        delegation: Arc<dyn DelegationPort>,
        local_source_label: impl Into<String>,
    ) -> Self {
        Self {
            store: coordinator.session_store(),
            route,
            auth,
            base_url: base_url.into(),
            delegation,
            local_source_label: local_source_label.into(),
            cancelled_peers: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            warm_tasks: Default::default(),
            pending_cold: Default::default(),
            fallback_cancels: Default::default(),
            allowed_cwd_root: None,
            model_catalog: Arc::new(arc_swap::ArcSwap::from_pointee(
                bridge_core::catalog::ModelCatalog::new(),
            )),
            metrics_endpoint: None,
            trace_config: TraceHttpConfig::default(),
            coordinator,
            liveness_board: Arc::new(TurnLivenessBoard::default()),
            drain: Arc::new(crate::drain::DrainController::new()),
            admin_token: AdminTokenPolicy::None,
        }
    }

    /// Configure a dedicated fail-closed admin bearer token for `/admin/sessions`, `/admin/drain`,
    /// and `SessionList`. When `Some`, `self.auth` (including `AlwaysGrant`) is never consulted
    /// for admin surfaces; an explicitly supplied empty token (`Some("")`) denies all admin
    /// requests rather than falling back to `self.auth`.
    #[must_use]
    pub fn with_admin_token(mut self, token: Option<String>) -> Self {
        self.admin_token = match token {
            None => AdminTokenPolicy::None,
            Some(t) if t.is_empty() => AdminTokenPolicy::DenyAll,
            Some(t) => AdminTokenPolicy::Required(t),
        };
        self
    }

    /// Graceful admission drain controller shared with `serve` shutdown.
    pub fn drain_controller(&self) -> &Arc<crate::drain::DrainController> {
        &self.drain
    }

    /// Cancellation token fired once `POST /admin/drain` (`exitWhenDrained: true`) or a signal-
    /// initiated drain observes zero active admissions, in-flight sessions, active workflows,
    /// active batches, and working tasks.
    pub fn drain_shutdown_token(&self) -> tokio_util::sync::CancellationToken {
        self.drain.shutdown_token()
    }

    /// Enter admission drain mode and, when `exit_when_drained` is true, spawn the single drain
    /// watcher that fires `drain_shutdown_token()` once all active work settles.
    pub fn start_drain(self: &Arc<Self>, exit_when_drained: bool) {
        self.drain.begin_drain(exit_when_drained);
        if exit_when_drained && self.drain.try_claim_watcher() {
            let watch_srv = Arc::clone(self);
            tokio::spawn(async move {
                loop {
                    let notified = watch_srv.drain.idle_notify().notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let status = watch_srv.drain_status().await;
                    if status.drained {
                        tokio::task::yield_now().await;
                        watch_srv.drain.trigger_shutdown();
                        break;
                    }
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                    }
                }
            });
        }
    }

    /// Compute a point-in-time snapshot of admission drain state. Fails closed (`drained = false`)
    /// if the durable task store cannot be queried for working tasks or active batches.
    pub async fn drain_status(&self) -> DrainStatus {
        let draining = self.drain.is_draining();
        let exit_when_drained = self.drain.exit_when_drained();
        let active_admissions = self.drain.active_admissions();
        let sessions = self.coordinator.list_sessions().await;
        let mut warm_sessions = 0usize;
        let mut idle_sessions = 0usize;
        let mut in_flight_sessions = 0usize;
        let mut cleanup_failed_sessions = 0usize;
        for s in &sessions {
            match s.state {
                "cleanup_failed" => cleanup_failed_sessions += 1,
                "expiring" => {
                    if s.in_flight {
                        in_flight_sessions += 1;
                    }
                }
                "idle" => {
                    warm_sessions += 1;
                    idle_sessions += 1;
                }
                _ => {
                    warm_sessions += 1;
                    if s.in_flight {
                        in_flight_sessions += 1;
                    }
                }
            }
        }
        // Acquire each map lock in a separate statement so locks are strictly non-nested.
        let active_cancels = self.workflow_cancels().lock().await.len();
        let active_runs = self.workflow_runs().lock().await.len();
        let active_workflows = active_cancels.max(active_runs);
        let active_batch_cancels = match self.batch() {
            Some(runtime) => runtime.batch_cancels.lock().await.len(),
            None => 0,
        };
        let (working_tasks, working_store_error) = match self.task_store().working_tasks().await {
            Ok(rows) => (rows.len(), false),
            Err(error) => {
                tracing::warn!(error = %error, "drain status failed to read working tasks");
                (0, true)
            }
        };
        let (durable_active_batches, batch_store_error) =
            match self.task_store().active_batches().await {
                Ok(rows) => (rows.len(), false),
                Err(error) => {
                    tracing::warn!(error = %error, "drain status failed to read active batches");
                    (0, true)
                }
            };
        let active_batches = active_batch_cancels.max(durable_active_batches);
        let task_store_error = working_store_error || batch_store_error;
        let drained = draining
            && active_admissions == 0
            && in_flight_sessions == 0
            && active_workflows == 0
            && active_batches == 0
            && working_tasks == 0
            && !task_store_error;
        DrainStatus {
            draining,
            drained,
            exit_when_drained,
            active_admissions,
            in_flight_sessions,
            idle_sessions,
            warm_sessions,
            cleanup_failed_sessions,
            active_workflows,
            active_batches,
            working_tasks,
            task_store_error,
        }
    }

    /// Share the heartbeat board the agents' backends register their turns on. Without it the
    /// server reads its own empty board, and `TaskLiveness` finds no turn.
    #[must_use]
    pub fn with_liveness_board(mut self, board: Arc<TurnLivenessBoard>) -> Self {
        self.liveness_board = board;
        self
    }

    /// The heartbeat board `TaskLiveness` reads.
    pub fn liveness_board(&self) -> &Arc<TurnLivenessBoard> {
        &self.liveness_board
    }

    /// Set the global root path that gates per-request session cwds (session_cwd increment).
    /// Builder over [`InboundServer::from_coordinator`]; wired from `allowed_cwd_root` in the
    /// top-level config. `None` (the default) → no global root restriction.
    #[must_use]
    pub fn with_allowed_cwd_root(mut self, root: Option<String>) -> Self {
        self.allowed_cwd_root = root;
        self
    }

    /// Attach the live model catalog handle (advertise-models). Builder over
    /// [`InboundServer::from_coordinator`]; `main` probes all agents at startup, wraps the
    /// result in an `ArcSwap`, and threads it here so the card reads the current catalog and
    /// a `SIGHUP` re-probe can atomically swap it.
    #[must_use]
    pub fn with_model_catalog(
        mut self,
        catalog: Arc<arc_swap::ArcSwap<bridge_core::catalog::ModelCatalog>>,
    ) -> Self {
        self.model_catalog = catalog;
        self
    }

    /// Optional Prometheus metrics route endpoint. Set `Some(...)` to mount
    /// `GET /metrics` with bearer-token auth and 200/401 semantics.
    #[must_use]
    pub fn with_metrics_endpoint(
        mut self,
        endpoint: Option<bridge_observ::MetricsEndpoint>,
    ) -> Self {
        self.metrics_endpoint = endpoint;
        self
    }

    #[must_use]
    pub fn with_trace_http_config(mut self, config: TraceHttpConfig) -> Self {
        self.trace_config = config;
        self
    }

    /// The adopted `Coordinator`. Every shared-state read routes through the private
    /// forwarders below; this exposes the owner itself for the handlers that call its
    /// service API (batch / inject / permit / clear / detached submit).
    #[doc(hidden)]
    pub fn coordinator(&self) -> &Arc<bridge_coordinator::Coordinator> {
        &self.coordinator
    }

    // ---- shared-state forwarders (#10 slice 7) ----
    // Named EXACTLY like the deleted DELEGATE fields so every read is `field()`; each
    // borrows the Coordinator's owned instance (`*_ref()`), preserving Arc identity so
    // a mutation on any surface is visible to all.
    fn registry(&self) -> &Arc<dyn AgentRegistry> {
        self.coordinator.registry_ref()
    }
    fn policy(&self) -> &Arc<dyn PolicyEngine> {
        self.coordinator.policy_ref()
    }
    fn task_store(&self) -> &Arc<dyn bridge_core::task_store::TaskStore> {
        self.coordinator.task_store_ref()
    }
    fn executor(&self) -> &Option<Arc<bridge_workflow::executor::WorkflowExecutor>> {
        self.coordinator.executor_ref()
    }
    fn workflows(
        &self,
    ) -> &Arc<
        std::collections::HashMap<
            bridge_core::ids::WorkflowId,
            Arc<bridge_workflow::graph::WorkflowGraph>,
        >,
    > {
        self.coordinator.workflows_ref()
    }
    fn session_manager(&self) -> &Arc<crate::session_manager::SessionManager> {
        &self.coordinator.session_manager
    }
    fn permission_registry(&self) -> &Option<Arc<PermissionRegistry>> {
        self.coordinator.permission_registry_ref()
    }
    fn batch(&self) -> &Option<BatchRuntime> {
        self.coordinator.batch_ref()
    }
    fn bindings(&self) -> &Arc<tokio::sync::Mutex<HashMap<TaskId, TaskBinding>>> {
        self.coordinator.bindings_ref()
    }
    fn workflow_cancels(
        &self,
    ) -> &Arc<tokio::sync::Mutex<HashMap<TaskId, tokio_util::sync::CancellationToken>>> {
        self.coordinator.workflow_cancels_ref()
    }
    fn workflow_runs(
        &self,
    ) -> &Arc<tokio::sync::Mutex<HashMap<ContextId, tokio_util::sync::CancellationToken>>> {
        self.coordinator.workflow_runs_ref()
    }
    fn progress_hubs(
        &self,
    ) -> &Arc<tokio::sync::Mutex<HashMap<TaskId, Arc<crate::reattach::TaskProgressHub>>>> {
        self.coordinator.progress_hubs_ref()
    }

    /// Test-only: is a progress hub currently registered for `task`? Used by the
    /// reattach tests to assert hub-before-spawn insertion and hub cleanup on
    /// terminal (the `progress_hubs` field is `pub(crate)`, so integration tests in
    /// a separate crate cannot inspect it directly).
    #[doc(hidden)]
    pub async fn has_progress_hub_for_test(&self, task: &TaskId) -> bool {
        self.progress_hubs().lock().await.contains_key(task)
    }

    /// Build the axum router, mounting the Agent Card and JSON-RPC endpoint.
    pub fn router(self: Arc<Self>) -> Router {
        let router = Router::new()
            .route("/.well-known/agent-card.json", get(serve_card))
            .route("/turns/:turn_id", get(turn_row))
            .route("/tasks/:id/journal.jsonl", get(task_journal_jsonl))
            .route("/tasks/:id/artifacts/:node", get(task_artifact))
            .route("/admin/sessions", get(admin_sessions))
            .route(
                "/admin/drain",
                get(admin_drain_status).post(admin_drain_start),
            )
            .route("/", post(jsonrpc));
        let router = if self.metrics_endpoint.is_some() {
            router.route("/metrics", get(metrics))
        } else {
            router
        };
        router.with_state(self)
    }

    // ---- pipeline helpers (shared by streaming + unary paths) ----

    /// Run the auth -> version -> route gates. On success returns the routed
    /// `(TaskId, SessionId, Vec<Part>)` for the translator. On failure returns
    /// the `BridgeError` (the caller maps it to a JSON-RPC error). The backend
    /// is NOT touched here, so a rejecting gate never reaches `prompt`.
    fn gate(&self, headers: &HeaderMap, params: &Value) -> Result<RoutedCall, BridgeError> {
        self.gate_with_route_mode(headers, params, false)
    }

    fn gate_before_direct_admission(
        &self,
        headers: &HeaderMap,
        params: &Value,
    ) -> Result<RoutedCall, BridgeError> {
        self.gate_with_route_mode(headers, params, true)
    }

    fn gate_with_route_mode(
        &self,
        headers: &HeaderMap,
        params: &Value,
        defer_registry_default: bool,
    ) -> Result<RoutedCall, BridgeError> {
        // 1. Authorize. We derive a minimal InboundRequest from the bearer token.
        let token = bearer_token(headers);
        let inbound = match token {
            Some(t) => InboundRequest::with_token(&t),
            None => InboundRequest::anon(),
        };
        let auth = self.auth.authorize(&inbound)?;

        // 2. Version gate: the A2A-Version header must match our pinned version.
        let version = headers
            .get(SVC_PARAM_VERSION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(A2A_PINNED_VERSION);
        assert_supported_version(version)?;

        // 2b. H1: reject a message with NO extractable text content. Done BEFORE routing
        //     so message validity is independent of routing — a prober can't distinguish
        //     "valid agent, bad content" from "invalid agent" by the error. An empty
        //     `parts` would otherwise reach the backend as a contentless prompt (zero ACP
        //     content blocks) and surface as an opaque "agent crashed".
        let parts = parts_from_params(params);
        if parts.is_empty() {
            return Err(BridgeError::InvalidRequest {
                field: "message: no text content (expected message.parts[].text or message.text)",
            });
        }

        // 3. Route. Parse skill/agent/overrides from params and pass to route decision. The
        //    target (Local vs Delegate) is carried through so the handler picks
        //    the local-backend producer or the delegation producer.
        //    Invalid metadata (bad agent id, unknown effort) returns InvalidRequest → client error.
        let task_meta = task_meta_from_params(params)?;
        let (target, default_route_deferred) = if defer_registry_default {
            match self.route.route_before_default(&task_meta)? {
                Some(target) => (target, false),
                None => (
                    RouteTarget::Local(
                        AgentId::parse("unresolved").expect("fixed unresolved agent id is valid"),
                    ),
                    true,
                ),
            }
        } else {
            (self.route.route(&task_meta)?, false)
        };

        // A fork is a first turn of a NEW context on a single local agent. Workflows, fan-out and
        // delegation have no session to fork; refused before anything else about the route, and before
        // any state exists.
        let fork_from = fork_from_params(params)?;
        if fork_from.is_some() && !matches!(target, RouteTarget::Local(_)) {
            return Err(BridgeError::ForkRefused {
                reason: ForkRefusal::BackendUnsupported,
            });
        }

        if matches!(&target, RouteTarget::Workflow(_)) {
            let text = parts
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            bridge_core::task_spec::validate_input(&text)?;
        }

        let context_id = context_id_from_params(params)?;
        let handoff_from = source_context(params, "a2a-bridge.handoff_from")?;
        if handoff_from.is_some()
            && (fork_from.is_some()
                || context_id.is_none()
                || task_meta.agent.is_none()
                || task_meta.skill.is_some()
                || (!default_route_deferred
                    && !matches!(&target,RouteTarget::Local(id) if Some(id)==task_meta.agent.as_ref()))
                || self.coordinator().has_budget_policy())
        {
            return Err(BridgeError::InvalidRequest {
                field: "a2a-bridge.handoff_from",
            });
        }
        if context_id.is_some()
            && !matches!(target, RouteTarget::Local(_) | RouteTarget::Workflow(_))
        {
            return Err(BridgeError::InvalidRequest {
                field: "contextId is not supported for this route",
            });
        }
        // The new context's id is the request's, else minted here and returned as usual.
        let context_id = match (&fork_from, context_id) {
            (Some(_), None) => Some(ContextId::parse(a2a::new_context_id())?),
            (_, context_id) => context_id,
        };

        // 3b. Parse + validate the per-request cwd (a2a-bridge.cwd).  Validation
        //     must happen BEFORE task/session ids are derived so a malformed request
        //     is rejected before any state is created.
        let session_cwd = session_cwd_from_params(params, self.allowed_cwd_root.as_deref())
            .map_err(|error| {
                if fork_from.is_some() && cwd_escapes_root(params, self.allowed_cwd_root.as_deref())
                {
                    BridgeError::ForkRefused {
                        reason: ForkRefusal::CwdOutsideRoot,
                    }
                } else {
                    error
                }
            })?;
        // 3c. Per-request turn liveness (`a2a-bridge.{silence,work}_cutoff_secs`,
        //     `a2a-bridge.client_watching`): refused before any state is created when invalid.
        let liveness = RequestLivenessParams::from_a2a_metadata(
            params
                .get("message")
                .and_then(|m| m.get("metadata"))
                .and_then(Value::as_object),
        )?;
        let traceparent = headers
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .and_then(bridge_core::ports::TraceParent::parse_header_value);
        let prompt_id = params
            .get("message")
            .and_then(|m| m.get("metadata"))
            .and_then(|md| md.get("a2a-bridge.prompt_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // 4. Derive task/session ids from params (best-effort; v1 stubs allowed).
        let task = task_id_from_params(params)?;
        let session = SessionId::parse(format!("session-{}", task.as_str()))
            .unwrap_or_else(|_| SessionId::parse("session-default").unwrap());
        Ok(RoutedCall {
            task,
            session,
            parts,
            target,
            default_route_deferred,
            auth,
            // Per-request overrides ride along so LOCAL dispatch can compute the
            // effective config (entry defaults layered with these) before the prompt.
            overrides: task_meta.overrides,
            traceparent,
            prompt_id,
            context_id,
            fork_from,
            handoff_from,
            agent_explicit: task_meta.agent.is_some() || task_meta.skill.is_some(),
            session_cwd,
            liveness,
        })
    }
}

/// Single-cancel guard for an active delegated task. Atomically check-and-insert
/// the local task id into the shared set, returning `true` exactly once per task
/// — the caller that gets `true` "wins the race" and must POST the upstream
/// `delegation.cancel(peer)`; all later callers get `false` and must skip.
async fn try_win_peer_cancel(
    guard: &Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    local: &TaskId,
) -> bool {
    guard.lock().await.insert(local.as_str().to_owned())
}

/// Per-source single-cancel guard. Like [`try_win_peer_cancel`] but keyed by an
/// arbitrary string so fan-out can guard each source independently
/// (`"{task}:kiro"`, `"{task}:peer"`) while plain-delegate keeps using the bare
/// task id. Returns `true` exactly once per key — the winner performs the cancel.
async fn try_win_cancel_key(
    guard: &Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    key: String,
) -> bool {
    guard.lock().await.insert(key)
}

/// The result of the gate: the routed call ready for the translator or delegation.
struct RoutedCall {
    task: TaskId,
    session: SessionId,
    parts: Vec<Part>,
    target: RouteTarget,
    default_route_deferred: bool,
    auth: AuthContext,
    /// Per-request config overrides parsed from `a2a-bridge.{model,effort,mode}`.
    /// LOCAL dispatch layers these on the resolved entry's defaults via
    /// [`effective_config`] before `configure_session`. The selected `AgentId`
    /// itself is carried by `target` (`RouteTarget::Local(id)`).
    overrides: Option<AgentOverride>,
    traceparent: Option<bridge_core::ports::TraceParent>,
    prompt_id: Option<String>,
    /// A2A contextId for warm continuation (Slice 0). Honored only on the Local route. None = legacy.
    #[allow(dead_code)]
    context_id: Option<ContextId>,
    /// `a2a-bridge.fork_from`: the idle warm context whose agent session this request's NEW context
    /// (`context_id`, always set with it) forks. Honored only on the Local route; never forwarded to
    /// a peer (delegation sends no request metadata at all).
    fork_from: Option<ContextId>,
    handoff_from: Option<ContextId>,
    /// Whether the request named its agent or skill. A fork that did not takes its source's agent
    /// rather than the registry default.
    agent_explicit: bool,
    /// Per-request working directory parsed from `a2a-bridge.cwd`.
    /// Distinct from `AgentOverride` so it reaches both single-agent and workflow
    /// dispatch (AgentOverride is dropped for workflows). `None` when absent.
    /// Applied by Tasks 6 (single-agent) and 7 (workflow).
    session_cwd: Option<SessionCwd>,
    /// Per-request turn liveness from `a2a-bridge.*` metadata. Distinct from `AgentOverride`;
    /// applied to local unary and streaming turns, and to a fan-out's local leg, by
    /// [`served_turn_liveness`], never to a workflow.
    liveness: RequestLivenessParams,
}

/// The liveness request of a served local turn: the request's cutoffs, registered on the
/// heartbeat board under the task id. `client_watching` is honoured only where the caller
/// says the turn dies with its client: unary `message/send`, whose dropped request future
/// drops the turn's stream, which cancels the ACP prompt.
fn served_turn_liveness(
    routed: &RoutedCall,
    honour_client_watching: bool,
) -> TurnLivenessRequestV1 {
    TurnLivenessRequestV1 {
        silence: routed.liveness.silence,
        work_cutoff: routed.liveness.work_cutoff,
        client_watching: honour_client_watching && routed.liveness.client_watching,
        observer_key: Some(routed.task.as_str().to_owned()),
    }
}

/// Stage `liveness` for the next turn on `session`: on its `TurnMeta` when it has one, else on
/// its own (a cold turn has no `TurnMeta`).
async fn stage_served_turn(
    backend: &dyn AgentBackend,
    session: &SessionId,
    meta: Option<TurnMeta>,
    liveness: TurnLivenessRequestV1,
) {
    match meta {
        Some(meta) => {
            backend
                .configure_turn(session, TurnMeta { liveness, ..meta })
                .await
        }
        None => backend.configure_turn_liveness(session, liveness).await,
    }
}

/// Extract the resolved `AgentId` from a `RouteTarget::Local`, falling back to the
/// registry default for any non-Local target (the fan-out local source resolves the
/// default; Delegate never reaches here).
fn local_agent_id(srv: &InboundServer, target: &RouteTarget) -> AgentId {
    match target {
        RouteTarget::Local(id) => id.clone(),
        _ => srv.registry().default_id(),
    }
}

/// LOCAL dispatch — binding-driven (T11). If the task already has a [`TaskBinding`]
/// (a FOLLOW-UP / re-send for a live task) reuse the BOUND backend directly: bypass
/// `route()`/`resolve()`/`configure_session` entirely, so a concurrent registry edit
/// (the bound agent removed) can't make a follow-up fail or hit the wrong backend.
/// Otherwise (a FIRST message) resolve the agent id to a `(backend, lease)`, compute
/// its effective config (entry defaults layered with the per-request override), apply
/// it via `configure_session`, insert a [`TaskBinding`], and hand back a
/// [`BindingGuard`] so the producer evicts on exit. On resolve/configure failure the
/// error propagates (callers map it to a `Failed` terminal / JSON-RPC error).
///
/// Bind-before-spawn: callers run this in the handler BEFORE spawning the producer,
/// so the binding exists the instant the call returns — a follow-up or cancel can
/// never race an async bind window.
/// Accounting starts before checkout/resolution; reusable bindings remain plain.
type ServedAdmission = (
    Arc<bridge_core::domain::AgentEntry>,
    Option<bridge_core::accounting::BillingSnapshotV1>,
    Arc<dyn Fn() -> bool + Send + Sync>,
    Arc<bridge_coordinator::dispatch::ColdAbortControl>,
    bool, // Unary fan-out keeps its original local accounting node.
);

fn fallback_refusal(error: &BridgeError) -> bool {
    matches!(error, BridgeError::ConfigMismatch { field } if field.starts_with("fallback"))
        || matches!(error, BridgeError::SessionExpired)
}

async fn accounted_local_dispatch(
    srv: &Arc<InboundServer>,
    agent: &AgentId,
    routed: &RoutedCall,
    diagnostic: Arc<dyn DiagnosticObserver>,
    owner: bridge_core::ids::AttemptIdentity,
    receiver: Option<&tokio::sync::mpsc::Sender<Result<Event, BridgeError>>>,
    admitted: Option<&ServedAdmission>,
) -> Result<LocalDispatch, bridge_core::translator::AccountingFailureV1> {
    // A fork that named no agent runs the source's, for dispatch and accounting alike.
    let inherited = forked_agent(srv, agent, routed).await;
    let agent = &inherited;
    if srv.coordinator().has_budget_policy() {
        return governed_local_dispatch(srv, agent, routed, diagnostic, owner, receiver)
            .await
            .map_err(bridge_coordinator::Coordinator::direct_preparation_failure);
    }
    if let Some(ctx) = routed
        .context_id
        .as_ref()
        .filter(|_| admitted.is_none() && routed.fork_from.is_none())
    {
        let sm = srv.session_manager();
        let overrides = routed.overrides.clone().unwrap_or_default();
        let selected = if let Some(source) = &routed.handoff_from {
            let plan = sm
                .plan_handoff(
                    routed.auth.caller_id(),
                    source,
                    ctx,
                    agent,
                    Some(&overrides),
                    routed.session_cwd.as_ref(),
                )
                .await?;
            Some((plan.config().clone(), futures::future::Either::Left(plan)))
        } else {
            sm.retained_selection(ctx, &overrides)
                .await
                .filter(|pin| {
                    let fp = pin.fingerprint();
                    agent == &fp.agent
                        && fp.cwd.as_deref() == routed.session_cwd.as_ref().map(SessionCwd::as_str)
                        && overrides
                            .mode
                            .as_ref()
                            .is_none_or(|m| Some(m) == fp.config.mode.as_ref())
                })
                .map(|pin| {
                    (
                        pin.fingerprint().config.clone(),
                        futures::future::Either::Right(pin),
                    )
                })
        };
        if let Some((config, selection)) = selected {
            let billing = match &selection {
                futures::future::Either::Left(plan) => plan.billing_snapshot(),
                futures::future::Either::Right(pin) => pin.billing_snapshot(),
            };
            let usage = srv
                .coordinator()
                .prepare_usage_selection_with_billing(
                    owner,
                    agent.as_str().into(),
                    Some(config),
                    "direct",
                    None,
                    billing,
                )
                .await?;
            let turn = match selection {
                futures::future::Either::Left(plan) => {
                    Box::pin(sm.checkout_handoff(plan, diagnostic.clone())).await
                }
                futures::future::Either::Right(pin) => {
                    sm.checkout_retained(ctx, &pin, diagnostic.clone()).await
                }
            };
            let result = match turn {
                Err(error) => Err(error),
                Ok(turn) => {
                    let guard = WarmCompletionGuard::finish_owner(
                        sm.clone(),
                        ctx.clone(),
                        turn.generation,
                        turn.op.clone(),
                        turn.expiry_intent.clone(),
                        diagnostic.clone(),
                    );
                    warm_local_dispatch_prepared(
                        srv,
                        agent,
                        routed,
                        diagnostic,
                        mint_turn_id,
                        Some((turn, guard)),
                    )
                    .await
                    .expect("retained dispatch has a context")
                }
            };
            let (mut local, usage) = bridge_core::translator::settle_usage_preparation_v1(
                result.map_err(Into::into),
                usage,
            )
            .await?;
            local.usage = usage;
            return Ok(local);
        }
    }
    let bound_config = srv.bindings().lock().await.get(&routed.task).map(|b| {
        let billing = srv
            .registry()
            .billing_snapshot_for_lease(&b.agent, b.lease.as_ref())
            .ok()
            .flatten()
            .or_else(|| b.billing.clone());
        (b.agent.clone(), b.eff.clone(), billing)
    });
    let mut fresh_bound = None;
    let mut pinned_fork = None;
    let mut missing_bound_agent = false;
    let mut missing_fork_source = false;
    let usage = if let Some(entry) = admitted {
        srv.coordinator()
            .prepare_usage_selection_with_billing(
                owner,
                agent.as_str().into(),
                Some(effective_config(&entry.0, routed.overrides.as_ref())),
                if entry.4 { "fanout_local" } else { "direct" },
                entry.4.then(|| srv.local_source_label.clone()),
                entry.1.as_ref(),
            )
            .await?
    } else if routed.fork_from.is_some() {
        // Fork accounting takes precedence over any active cold TaskBinding on the same taskId
        // so a fork never bypasses `forked_selection` or runs unpinned.
        match forked_selection(srv, routed).await? {
            // A fork runs the source's effective config under the request's overrides.
            Some(selection) => {
                let usage = srv
                    .coordinator()
                    .prepare_usage_selection_with_billing(
                        owner,
                        agent.as_str().into(),
                        Some(selection.config.clone()),
                        "direct",
                        None,
                        selection.billing_snapshot(),
                    )
                    .await?;
                pinned_fork = Some(selection);
                usage
            }
            None => {
                // The requested fork source did not exist when accounting prepared.
                // Never fall through to unpinned fork checkout (a concurrent mint during
                // accounting could copy an unpinned source before the translator rejects it).
                missing_fork_source = true;
                srv.coordinator()
                    .prepare_usage_selection_with_billing(
                        owner,
                        agent.as_str().into(),
                        None,
                        "direct",
                        None,
                        None,
                    )
                    .await?
            }
        }
    } else {
        match bound_config {
            Some((agent, config, billing)) => {
                srv.coordinator()
                    .prepare_usage_selection_with_billing(
                        owner,
                        agent.as_str().into(),
                        Some(config),
                        "direct",
                        None,
                        billing.as_ref(),
                    )
                    .await?
            }
            None => {
                fresh_bound = srv.registry().bind_entry_use(agent);
                match &fresh_bound {
                    Some(bound) => {
                        srv.coordinator()
                            .prepare_usage_selection_with_billing(
                                owner,
                                agent.as_str().into(),
                                Some(effective_config(&bound.entry, routed.overrides.as_ref())),
                                "direct",
                                None,
                                bound.billing_snapshot(),
                            )
                            .await?
                    }
                    None if srv.registry().supports_admitted_resolution() => {
                        // Do not re-bind inside `prepare_usage` after a missing-agent bind
                        // miss: a reload adding A and replacing it with B would bill A and
                        // execute B. Record an unbound preparation and refuse UnknownAgent.
                        missing_bound_agent = true;
                        srv.coordinator()
                            .prepare_usage_selection_with_billing(
                                owner,
                                agent.as_str().into(),
                                None,
                                "direct",
                                None,
                                None,
                            )
                            .await?
                    }
                    None => {
                        srv.coordinator()
                            .prepare_usage(
                                owner,
                                agent,
                                routed.overrides.as_ref(),
                                None,
                                "direct",
                                None,
                            )
                            .await?
                    }
                }
            }
        }
    };
    let result = if missing_fork_source {
        Err(BridgeError::ForkRefused {
            reason: bridge_core::error::ForkRefusal::SourceNotFound,
        })
    } else if missing_bound_agent {
        Err(BridgeError::UnknownAgent {
            id: agent.as_str().into(),
        })
    } else {
        match warm_local_dispatch_bound(
            srv,
            agent,
            routed,
            diagnostic.clone(),
            fresh_bound.as_ref(),
            pinned_fork.as_ref(),
        )
        .await
        {
            Some(result) => result,
            None => {
                resolve_configure_bind(
                    srv,
                    agent,
                    routed,
                    routed.overrides.as_ref(),
                    routed.session_cwd.clone(),
                    diagnostic,
                    admitted,
                    fresh_bound.as_ref(),
                )
                .await
            }
        }
    };
    let (mut dispatch, usage) =
        bridge_core::translator::settle_usage_preparation_v1(result.map_err(Into::into), usage)
            .await?;
    dispatch.usage = usage;
    Ok(dispatch)
}

/// The agent a local turn runs on. A fork that named neither an agent nor a skill takes its
/// source's agent, not the registry default; an explicit agent is kept, and a conflicting one is
/// then refused by the fork as it is for any warm context. Every other turn keeps `agent`.
async fn forked_agent(srv: &Arc<InboundServer>, agent: &AgentId, routed: &RoutedCall) -> AgentId {
    if routed.agent_explicit {
        return agent.clone();
    }
    match &routed.fork_from {
        Some(source) => srv
            .session_manager()
            .accounting_selection(source)
            .await
            .map_or_else(|| agent.clone(), |(source_agent, _)| source_agent),
        None => agent.clone(),
    }
}

/// The effective config a forked turn will run with: the source context's recorded config with the
/// request's per-message overrides on top. `None` for a request that is not a fork, or whose source
/// is gone (the fork itself then refuses).
async fn forked_selection(
    srv: &Arc<InboundServer>,
    routed: &RoutedCall,
) -> Result<Option<bridge_coordinator::session_manager::ForkSelection>, BridgeError> {
    let Some(source) = routed.fork_from.as_ref() else {
        return Ok(None);
    };
    srv.session_manager()
        .fork_selection(source, routed.overrides.as_ref())
        .await
}

/// Exact cold-route ownership. The binding's lease identifies its instance across eviction;
/// the immutable entry identifies config-only reloads that do not retire that lease.
struct ColdTurnClaim {
    registry: Arc<dyn AgentRegistry>,
    entry: Arc<bridge_core::domain::AgentEntry>,
    backend: Arc<dyn AgentBackend>,
    lease: Arc<dyn Lease>,
    bindings: Arc<tokio::sync::Mutex<HashMap<TaskId, TaskBinding>>>,
    task: TaskId,
    session: SessionId,
    cleaned: std::sync::atomic::AtomicBool,
    applying: std::sync::atomic::AtomicBool,
}

struct FailedColdLease {
    _lease: Arc<dyn Lease>,
}
impl Lease for FailedColdLease {
    fn is_retired(&self) -> bool {
        true
    }
}

impl ColdTurnClaim {
    fn validate(&self) -> Result<(), BridgeError> {
        if self.lease.is_retired()
            || !self
                .registry
                .entry_snapshot(&self.entry.id)
                .is_some_and(|entry| Arc::ptr_eq(&entry, &self.entry))
        {
            return Err(BridgeError::ConfigMismatch {
                field: "cold claim identity",
            });
        }
        Ok(())
    }

    fn start_cleanup(
        &self,
    ) -> tokio::task::JoinHandle<Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError>>
    {
        self.start_cleanup_with(false)
    }

    fn start_cleanup_with(
        &self,
        forget: bool,
    ) -> tokio::task::JoinHandle<Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError>>
    {
        self.cleaned
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (bindings, task, lease, backend, session) = (
            self.bindings.clone(),
            self.task.clone(),
            self.lease.clone(),
            self.backend.clone(),
            self.session.clone(),
        );
        tokio::spawn(async move {
            let retired: Arc<dyn Lease> = Arc::new(FailedColdLease {
                _lease: lease.clone(),
            });
            {
                let mut bindings = bindings.lock().await;
                if let Some(binding) = bindings
                    .get_mut(&task)
                    .filter(|b| Arc::ptr_eq(&b.lease, &lease) && b.session == session)
                {
                    // Refuse reuse while cleanup is in flight or its outcome is uncertain.
                    binding.lease = retired.clone();
                } else if forget {
                    return Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete);
                }
            }
            // Unique incarnation keys let the backend run without the bindings lock.
            let result = if forget {
                backend.forget_session_checked(&session).await
            } else {
                backend.release_session_checked(&session).await
            };
            if matches!(
                result,
                Ok(bridge_core::ports::BackendCleanupDispositionV1::Complete)
            ) {
                let mut bindings = bindings.lock().await;
                if bindings
                    .get(&task)
                    .is_some_and(|b| Arc::ptr_eq(&b.lease, &retired) && b.session == session)
                {
                    bindings.remove(&task);
                }
            }
            result
        })
    }

    async fn cleanup(
        &self,
    ) -> Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError> {
        self.start_cleanup()
            .await
            .map_err(|_| BridgeError::InvalidStateTransition)?
    }
}

impl Lease for ColdTurnClaim {
    fn is_retired(&self) -> bool {
        self.lease.is_retired()
    }
}

impl Drop for ColdTurnClaim {
    fn drop(&mut self) {
        if self.cleaned.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // Checked forget can also be uncertain, so it uses the same retirement protocol.
        drop(self.start_cleanup_with(!self.applying.load(std::sync::atomic::Ordering::SeqCst)));
    }
}

#[async_trait::async_trait]
impl bridge_core::accounting::DirectPromptGateV1 for ColdTurnClaim {
    async fn first_poll(
        &self,
        session: &SessionId,
        backend: &Arc<dyn AgentBackend>,
        prompt: &mut bridge_core::accounting::DirectPromptFutureV1<'_>,
    ) -> Result<
        std::task::Poll<Result<bridge_core::ports::BackendStream, BridgeError>>,
        bridge_core::translator::AccountingFailureV1,
    > {
        let validation = self.validate().and_then(|()| {
            if session == &self.session && Arc::ptr_eq(backend, &self.backend) {
                Ok(())
            } else {
                Err(BridgeError::ConfigMismatch {
                    field: "cold prompt identity",
                })
            }
        });
        if let Err(error) = validation {
            return Err(
                bridge_core::translator::AccountingFailureV1::before_prompt(error)
                    .with_checked_cleanup(self.cleanup().await),
            );
        }
        Ok(futures::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::pin::Pin::new(&mut *prompt).poll(cx))
        })
        .await)
    }
}

async fn governed_local_dispatch(
    srv: &Arc<InboundServer>,
    agent: &AgentId,
    routed: &RoutedCall,
    diagnostic: Arc<dyn DiagnosticObserver>,
    owner: bridge_core::ids::AttemptIdentity,
    receiver: Option<&tokio::sync::mpsc::Sender<Result<Event, BridgeError>>>,
) -> Result<LocalDispatch, bridge_core::translator::AccountingFailureV1> {
    use bridge_core::translator::AccountingFailureV1;
    let closed = || receiver.is_some_and(|tx| tx.is_closed());
    if let Some(ctx) = &routed.context_id {
        let claim = match &routed.fork_from {
            Some(source) => {
                srv.session_manager()
                    .claim_fork_turn_observed(
                        source,
                        ctx,
                        agent.clone(),
                        routed.overrides.clone(),
                        routed.session_cwd.clone(),
                        diagnostic.clone(),
                    )
                    .await?
            }
            None => {
                srv.session_manager()
                    .claim_turn_observed(
                        ctx,
                        agent.clone(),
                        routed.overrides.clone(),
                        routed.session_cwd.clone(),
                        diagnostic.clone(),
                    )
                    .await?
            }
        };
        let (claim, usage) = srv.coordinator().prepare_direct_claim(claim, owner).await?;
        if closed() {
            claim.rollback().await?;
            return Err(AccountingFailureV1::canceled_before_prompt()
                .settle(Some(usage))
                .await);
        }
        // Once first-polled, admission owns its outcome even if the receiver disappears.
        let (claim, usage) = claim.admit(usage).await?;
        if closed() {
            claim.rollback().await?;
            return Err(AccountingFailureV1::canceled_before_prompt()
                .settle(Some(usage))
                .await);
        }
        let dispatch = claim.apply(usage).await?;
        let result = warm_local_dispatch_prepared(
            srv,
            agent,
            routed,
            diagnostic,
            mint_turn_id,
            Some((dispatch.turn, dispatch.completion)),
        )
        .await
        .expect("governed warm dispatch has a context");
        let (mut local, usage) = bridge_core::translator::settle_usage_preparation_v1(
            result.map_err(Into::into),
            Some(dispatch.usage),
        )
        .await?;
        local.usage = usage;
        return Ok(local);
    }
    // Governed cold requests never reuse a live binding. Bind + resolve one exact
    // generation before admission; apply still checks for a concurrent fresh winner
    // under the binding lock.
    let bound = srv.registry().bind_entry_use(agent);
    let resolved = match &bound {
        Some(bound) => {
            srv.registry()
                .resolve_bound_entry(bound, diagnostic)
                .await?
        }
        None => srv.registry().resolve_observed(agent, diagnostic).await?,
    };
    let billing = bound
        .as_ref()
        .and_then(|bound| bound.billing_snapshot().cloned());
    let eff = effective_config(&resolved.entry, routed.overrides.as_ref());
    let agent = resolved.entry.id.clone();
    let backend = resolved.backend;
    let lease: Arc<dyn Lease> = Arc::from(resolved.lease);
    let claim = |session| ColdTurnClaim {
        registry: srv.registry().clone(),
        entry: resolved.entry,
        backend: backend.clone(),
        lease: lease.clone(),
        bindings: srv.bindings().clone(),
        task: routed.task.clone(),
        session,
        cleaned: Default::default(),
        applying: Default::default(),
    };
    let usage = srv
        .coordinator()
        .prepare_usage_selection_with_billing(
            owner,
            agent.as_str().into(),
            Some(eff.clone()),
            "direct",
            None,
            billing.as_ref(),
        )
        .await?
        .ok_or(BridgeError::InvalidStateTransition)?;
    if closed() {
        return Err(AccountingFailureV1::canceled_before_prompt()
            .settle(Some(usage))
            .await);
    }
    let usage = usage.admit_direct().await?;
    if closed() {
        return Err(AccountingFailureV1::canceled_before_prompt()
            .settle(Some(usage))
            .await);
    }
    // Mint/register only after admission and under publication exclusion. Cancel
    // latches this incarnation while configure runs without the global lock.
    let bindings = srv.bindings().lock().await;
    let claim = match mint_cold_session() {
        Ok(session) => Arc::new(claim(session)),
        Err(error) => {
            drop(bindings);
            return Err(AccountingFailureV1::before_prompt(error)
                .settle(Some(usage))
                .await);
        }
    };
    let mut applying = false;
    let prepared = async {
        let canceled = tokio_util::sync::CancellationToken::new();
        {
            let mut pending = srv.pending_cold.lock().unwrap();
            if bindings.contains_key(&routed.task) || pending.contains_key(&routed.task) {
                return Err(AccountingFailureV1::before_prompt(
                    BridgeError::ConfigMismatch {
                        field: "cold binding identity",
                    },
                ));
            }
            claim
                .validate()
                .map_err(AccountingFailureV1::before_prompt)?;
            pending.insert(
                routed.task.clone(),
                PendingCold {
                    backend: backend.clone(),
                    lease: lease.clone(),
                    session: claim.session.clone(),
                    abort: canceled.clone(),
                },
            );
        }
        let pending = PendingColdGuard {
            pending: srv.pending_cold.clone(),
            task: routed.task.clone(),
            session: claim.session.clone(),
        };
        drop(bindings);
        applying = true;
        claim
            .applying
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let configured = backend
            .configure_session(
                &claim.session,
                &SessionSpec {
                    config: eff.clone(),
                    cwd: routed.session_cwd.clone(),
                },
            )
            .await;
        let mut bindings = srv.bindings().lock().await;
        // Atomic with cancel_backend_for: cancel sees either pending or published.
        drop(pending);
        if canceled.is_cancelled() {
            return Err(AccountingFailureV1::canceled_before_prompt());
        }
        configured.map_err(AccountingFailureV1::before_prompt)?;
        if bindings.contains_key(&routed.task) {
            return Err(AccountingFailureV1::before_prompt(
                BridgeError::ConfigMismatch {
                    field: "cold binding identity",
                },
            ));
        }
        claim
            .validate()
            .map_err(AccountingFailureV1::before_prompt)?;
        let obs_ctx = obs_ctx_for_dispatch(
            routed,
            &agent,
            eff.model.clone(),
            eff.effort.map(effort_to_string),
            eff.mode.clone(),
        )
        .map_err(AccountingFailureV1::before_prompt)?;
        bindings.insert(
            routed.task.clone(),
            TaskBinding {
                abort: Default::default(),
                session: claim.session.clone(),
                agent,
                backend: backend.clone(),
                eff,
                lease: lease.clone(),
                billing,
            },
        );
        let _ = srv.store.put(&routed.task, &claim.session).await;
        claim
            .applying
            .store(false, std::sync::atomic::Ordering::SeqCst);
        Ok(LocalDispatch {
            usage: None,
            backend,
            session: claim.session.clone(),
            seed: None,
            injects: vec![],
            turn_meta: None,
            guard: None,
            lease: Some(claim.clone()),
            warm_guard: None,
            abort: tokio_util::sync::CancellationToken::new(),
            obs_ctx,
        })
    }
    .await;
    let prepared = match prepared {
        Ok(dispatch) => Ok(dispatch),
        Err(failure) => Err(if applying {
            failure.with_checked_cleanup(claim.cleanup().await)
        } else {
            failure
        }),
    };
    let (mut dispatch, usage) = bridge_core::translator::settle_usage_preparation_v1(
        prepared,
        Some(usage.with_prompt_gate(claim)),
    )
    .await?;
    dispatch.usage = usage;
    Ok(dispatch)
}

// Registration/publication and cancel take bindings before pending_cold. Drop only
// removes its own pending incarnation, including configure errors and dropped futures.
struct PendingCold {
    backend: Arc<dyn AgentBackend>,
    lease: Arc<dyn Lease>,
    session: SessionId,
    abort: tokio_util::sync::CancellationToken,
}

struct PendingColdGuard {
    pending: Arc<std::sync::Mutex<HashMap<TaskId, PendingCold>>>,
    task: TaskId,
    session: SessionId,
}

impl PendingColdGuard {
    fn is_current(&self) -> bool {
        self.pending
            .lock()
            .unwrap()
            .get(&self.task)
            .is_some_and(|p| p.session == self.session)
    }
}

impl Drop for PendingColdGuard {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap();
        if pending
            .get(&self.task)
            .is_some_and(|p| p.session == self.session)
        {
            pending.remove(&self.task);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_configure_bind(
    srv: &InboundServer,
    agent_id: &AgentId,
    routed: &RoutedCall,
    overrides: Option<&AgentOverride>,
    session_cwd: Option<SessionCwd>,
    observer: Arc<dyn DiagnosticObserver>,
    admitted: Option<&ServedAdmission>,
    bound: Option<&bridge_core::ports::BoundEntryUseV1>,
) -> Result<LocalDispatch, BridgeError> {
    // Follow-up: a binding already exists → reuse the bound `(backend, eff)`, no
    // route/resolve/recompute. Re-stash the bound effective config with the per-request
    // cwd (harmless idempotent overwrite; it only affects a not-yet-minted session,
    // never retroactively re-configures a live one), then prompt the bound backend.
    {
        let bindings = srv.bindings().lock().await;
        if let Some(binding) = bindings.get(&routed.task) {
            if admitted.is_some() {
                return Err(BridgeError::ConfigMismatch {
                    field: "fallback binding",
                });
            }
            if bound.is_some() {
                return Err(BridgeError::ConfigMismatch {
                    field: "cold binding identity",
                });
            }
            let session = binding.session.clone();
            let backend = binding.backend.clone();
            let bound_agent = binding.agent.clone();
            let eff = binding.eff.clone();
            // Co-hold the lease: the first producer may evict the binding while we still drive it.
            let lease = binding.lease.clone();
            let abort = binding
                .abort
                .as_ref()
                .map(|control| control.token.clone())
                .unwrap_or_default();
            drop(bindings);
            backend
                .configure_session(
                    &session,
                    &SessionSpec {
                        config: eff.clone(),
                        cwd: session_cwd,
                    },
                )
                .await?;
            return Ok(LocalDispatch {
                usage: None,
                backend,
                session: session.clone(),
                seed: None,
                injects: Vec::new(),
                turn_meta: None,
                guard: None,
                lease: Some(lease),
                warm_guard: None,
                // Cold-bind: no warm handle to race a force-reset → a fresh, never-cancelled token.
                abort,
                obs_ctx: obs_ctx_for_dispatch(
                    routed,
                    &bound_agent,
                    eff.model.clone(),
                    eff.effort.map(effort_to_string),
                    eff.mode.clone(),
                )?,
            });
        }
    }
    // First message: resolve, configure, bind, and hand back an eviction guard.
    let resolved = if let Some((entry, _, scope, control, _)) = admitted {
        if control.token.is_cancelled() {
            return Err(BridgeError::SessionExpired);
        }
        if !scope() {
            return Err(BridgeError::ConfigMismatch {
                field: "fallback scope",
            });
        }
        srv.registry()
            .resolve_admitted_observed(entry, observer)
            .await?
    } else if let Some(bound) = bound {
        srv.registry().resolve_bound_entry(bound, observer).await?
    } else {
        srv.registry().resolve_observed(agent_id, observer).await?
    };
    if admitted.is_some_and(|entry| {
        !Arc::ptr_eq(&entry.0, &resolved.entry) || !(entry.2)() || entry.3.token.is_cancelled()
    }) {
        return Err(BridgeError::ConfigMismatch {
            field: "fallback entry",
        });
    }
    let binding_billing = admitted
        .and_then(|entry| entry.1.clone())
        .or_else(|| bound.and_then(|bound| bound.billing_snapshot().cloned()));
    let eff = effective_config(&resolved.entry, overrides);
    let obs_model = eff.model.clone();
    let obs_effort = eff.effort;
    let obs_mode = eff.mode.clone();
    let backend = resolved.backend.clone();
    let bindings = srv.bindings().lock().await;
    let session = mint_cold_session()?;
    let lease = Arc::new(ColdBindingLease::new(
        backend.clone(),
        session.clone(),
        Arc::from(resolved.lease),
    ));
    let canceled = admitted
        .map(|entry| entry.3.token.clone())
        .unwrap_or_default();
    {
        let mut pending = srv.pending_cold.lock().unwrap();
        if bindings.contains_key(&routed.task) || pending.contains_key(&routed.task) {
            return Err(BridgeError::ConfigMismatch {
                field: "cold binding identity",
            });
        }
        pending.insert(
            routed.task.clone(),
            PendingCold {
                backend: backend.clone(),
                lease: lease.clone(),
                session: session.clone(),
                abort: canceled.clone(),
            },
        );
    }
    let pending = PendingColdGuard {
        pending: srv.pending_cold.clone(),
        task: routed.task.clone(),
        session: session.clone(),
    };
    drop(bindings);
    if canceled.is_cancelled()
        || (admitted.is_some()
            && srv
                .store
                .cancel_requested(&routed.task)
                .await
                .unwrap_or(true))
    {
        return Err(BridgeError::SessionExpired);
    }
    backend
        .configure_session(
            &session,
            &SessionSpec {
                config: eff.clone(),
                cwd: session_cwd,
            },
        )
        .await?;
    if admitted.is_some_and(|(_, _, scope, _, _)| !scope()) {
        return Err(BridgeError::ConfigMismatch {
            field: "fallback scope",
        });
    }
    let mut bindings = srv.bindings().lock().await;
    // Atomic with cancel_backend_for and newer registrations. A stale configure
    // must neither publish over a newer incarnation nor retire its pending entry.
    if bindings.contains_key(&routed.task) || !pending.is_current() {
        return Err(BridgeError::ConfigMismatch {
            field: "cold publication identity",
        });
    }
    // A latched turn uses the ordinary abort projection.
    drop(pending);
    let abort = canceled.clone();
    if canceled.is_cancelled() {
        abort.cancel();
    } else {
        bindings.insert(
            routed.task.clone(),
            TaskBinding {
                abort: admitted.map(|entry| entry.3.clone()),
                session: session.clone(),
                agent: resolved.entry.id.clone(),
                backend: backend.clone(),
                eff,
                lease: lease.clone(),
                billing: binding_billing,
            },
        );
    }
    let guard = BindingGuard {
        bindings: srv.bindings().clone(),
        task: routed.task.clone(),
        backend: lease.clone(),
        session: session.clone(),
    };
    let _ = srv.store.put(&routed.task, &session).await;
    drop(bindings);
    Ok(LocalDispatch {
        usage: None,
        backend,
        session: session.clone(),
        seed: None,
        injects: Vec::new(),
        turn_meta: None,
        guard: Some(guard),
        lease: Some(lease),
        warm_guard: None,
        obs_ctx: obs_ctx_for_dispatch(
            routed,
            agent_id,
            obs_model,
            obs_effort.map(effort_to_string),
            obs_mode,
        )?,
        abort,
    })
}

fn mint_cold_session() -> Result<SessionId, BridgeError> {
    SessionId::parse(format!("cold-{}", mint_turn_id()?.as_str()))
}

fn mint_turn_id() -> Result<bridge_core::ids::TurnId, BridgeError> {
    generate_turn_id()
}

fn effort_to_string(effort: bridge_core::domain::Effort) -> String {
    match effort {
        bridge_core::domain::Effort::Minimal => "minimal".to_string(),
        bridge_core::domain::Effort::Low => "low".to_string(),
        bridge_core::domain::Effort::Medium => "medium".to_string(),
        bridge_core::domain::Effort::High => "high".to_string(),
        bridge_core::domain::Effort::Xhigh => "xhigh".to_string(),
        bridge_core::domain::Effort::Max => "max".to_string(),
    }
}

fn routed_session_context_id(routed: &RoutedCall) -> ContextId {
    routed
        .context_id
        .clone()
        .unwrap_or_else(|| ContextId::parse(routed.task.as_str()).expect("task id is non-empty"))
}

fn obs_ctx_for_dispatch(
    routed: &RoutedCall,
    agent: &AgentId,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
) -> Result<bridge_core::ports::TurnContext, BridgeError> {
    Ok(obs_ctx_for_dispatch_with_turn_id(
        routed,
        agent,
        model,
        effort,
        mode,
        mint_turn_id()?,
    ))
}

fn obs_ctx_for_dispatch_with_turn_id(
    routed: &RoutedCall,
    agent: &AgentId,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    turn_id: bridge_core::ids::TurnId,
) -> bridge_core::ports::TurnContext {
    bridge_core::ports::TurnContext {
        turn_id,
        session_id: routed_session_context_id(routed),
        task_id: Some(routed.task.clone()),
        workflow: None,
        node: None,
        attempt: 0,
        agent: agent.as_str().to_string(),
        model,
        effort,
        mode,
        prompt_id: routed.prompt_id.clone(),
        traceparent: routed.traceparent.clone(),
    }
}

/// Slice 0 warm path. Returns None when the request carries no contextId (caller uses
/// the legacy resolve_configure_bind); the SessionManager is always present (#10 slice 7).
/// Resolves ONCE inside the manager.
#[cfg(test)]
async fn warm_local_dispatch(
    srv: &Arc<InboundServer>,
    agent_id: &AgentId,
    routed: &RoutedCall,
    observer: Arc<dyn DiagnosticObserver>,
) -> Option<Result<LocalDispatch, BridgeError>> {
    warm_local_dispatch_bound(srv, agent_id, routed, observer, None, None).await
}

async fn warm_local_dispatch_bound(
    srv: &Arc<InboundServer>,
    agent_id: &AgentId,
    routed: &RoutedCall,
    observer: Arc<dyn DiagnosticObserver>,
    bound: Option<&bridge_core::ports::BoundEntryUseV1>,
    pinned_fork: Option<&bridge_coordinator::session_manager::ForkSelection>,
) -> Option<Result<LocalDispatch, BridgeError>> {
    warm_local_dispatch_prepared_bound(
        srv,
        agent_id,
        routed,
        observer,
        mint_turn_id,
        None,
        bound,
        pinned_fork,
    )
    .await
}

#[cfg(test)]
async fn warm_local_dispatch_with_turn_id_minter<F>(
    srv: &Arc<InboundServer>,
    agent_id: &AgentId,
    routed: &RoutedCall,
    observer: Arc<dyn DiagnosticObserver>,
    turn_id_minter: F,
) -> Option<Result<LocalDispatch, BridgeError>>
where
    F: FnOnce() -> Result<bridge_core::ids::TurnId, BridgeError>,
{
    warm_local_dispatch_prepared_bound(
        srv,
        agent_id,
        routed,
        observer,
        turn_id_minter,
        None,
        None,
        None,
    )
    .await
}

async fn warm_local_dispatch_prepared<F>(
    srv: &Arc<InboundServer>,
    agent_id: &AgentId,
    routed: &RoutedCall,
    observer: Arc<dyn DiagnosticObserver>,
    turn_id_minter: F,
    prepared: Option<(
        bridge_coordinator::session_manager::WarmTurn,
        WarmCompletionGuard,
    )>,
) -> Option<Result<LocalDispatch, BridgeError>>
where
    F: FnOnce() -> Result<bridge_core::ids::TurnId, BridgeError>,
{
    warm_local_dispatch_prepared_bound(
        srv,
        agent_id,
        routed,
        observer,
        turn_id_minter,
        prepared,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn warm_local_dispatch_prepared_bound<F>(
    srv: &Arc<InboundServer>,
    agent_id: &AgentId,
    routed: &RoutedCall,
    observer: Arc<dyn DiagnosticObserver>,
    turn_id_minter: F,
    prepared: Option<(
        bridge_coordinator::session_manager::WarmTurn,
        WarmCompletionGuard,
    )>,
    bound: Option<&bridge_core::ports::BoundEntryUseV1>,
    pinned_fork: Option<&bridge_coordinator::session_manager::ForkSelection>,
) -> Option<Result<LocalDispatch, BridgeError>>
where
    F: FnOnce() -> Result<bridge_core::ids::TurnId, BridgeError>,
{
    let ctx = routed.context_id.clone()?;
    let sm = srv.session_manager().clone();
    let completion_observer = observer.clone();
    let mut completion = None;
    let turn = match prepared {
        Some((turn, guard)) => {
            completion = Some(guard);
            Ok(turn)
        }
        None => match &routed.fork_from {
            Some(source) => {
                sm.checkout_fork_turn_pinned_observed(
                    source,
                    &ctx,
                    agent_id.clone(),
                    routed.overrides.clone(),
                    routed.session_cwd.clone(),
                    observer,
                    pinned_fork,
                )
                .await
            }
            None => match bound {
                Some(bound) => {
                    sm.checkout_bound_turn_observed(
                        &ctx,
                        bound,
                        routed.overrides.clone(),
                        routed.session_cwd.clone(),
                        observer,
                    )
                    .await
                }
                None => {
                    sm.checkout_turn_observed(
                        &ctx,
                        agent_id.clone(),
                        routed.overrides.clone(),
                        routed.session_cwd.clone(),
                        observer,
                    )
                    .await
                }
            },
        },
    };
    match turn {
        Ok(turn) => {
            // Checkout has already transitioned this exact generation/operation
            // to Running. Arm its sole completion owner before identity minting
            // or any other fallible setup so every early return settles it.
            let mut warm_guard = completion.unwrap_or_else(|| {
                WarmCompletionGuard::finish_owner(
                    sm,
                    ctx.clone(),
                    turn.generation,
                    turn.op.clone(),
                    turn.expiry_intent.clone(),
                    completion_observer,
                )
            });
            let turn_id = match turn_id_minter() {
                Ok(turn_id) => turn_id,
                Err(error) => return Some(Err(error)),
            };
            let obs_ctx = obs_ctx_for_dispatch_with_turn_id(
                routed,
                &turn.agent,
                turn.model.clone(),
                turn.effort.clone(),
                turn.mode.clone(),
                turn_id,
            );
            let turn_id = obs_ctx.turn_id.clone();
            let prefix_capability = turn.backend.prefix_attestation_capability();
            // Inbound direct dispatch has no per-node config surface (§6): harvest sanitization is permanently Off here.
            let prefix_attestation_request = match prefix_attestation_request_for_capability(
                HarvestSanitizationMode::Off,
                &prefix_capability,
            ) {
                Ok(request) => request,
                Err(error) => return Some(Err(error)),
            };
            if let Some(w) = &turn.usage_warning {
                tracing::warn!(target: "a2a_bridge::usage", ctx = %ctx.as_str(),
                    used = w.used, size = w.size, fraction = w.fraction, threshold = w.threshold,
                    "usage_threshold_warn");
            }
            srv.warm_tasks.bind(routed.task.clone(), &mut warm_guard);
            Some(Ok(LocalDispatch {
                usage: None,
                backend: turn.backend,
                session: turn.session,
                seed: turn.seed,
                injects: turn.injects,
                turn_meta: Some(TurnMeta {
                    context_id: ctx.clone(),
                    generation: turn.generation.get(),
                    op: turn.op.clone(),
                    turn_id,
                    // Inbound direct dispatch has no per-node config surface
                    // (§6): sanitization is permanently Off here.
                    requested_mode: HarvestSanitizationMode::Off,
                    prefix_attestation_request: prefix_attestation_request.clone(),
                    // Set where the turn is staged (`stage_served_turn`), which knows whether
                    // the route honours `client_watching`.
                    liveness: TurnLivenessRequestV1::default(),
                }),
                guard: None,
                lease: None,
                warm_guard: Some(warm_guard),
                // Warm: the handle's per-turn abort token — a force-reset cancels it (cancel-tokens F2).
                abort: turn.abort,
                obs_ctx,
            }))
        }
        Err(e) => Some(Err(e)),
    }
}

#[cfg(test)]
struct WarmWorkflowNodeDispatcher {
    sm: Arc<crate::session_manager::SessionManager>,
    parent: ContextId,
    cwd: Option<SessionCwd>,
}

#[cfg(test)]
#[async_trait::async_trait]
impl WorkflowNodeDispatcher for WarmWorkflowNodeDispatcher {
    async fn checkout(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        _run_id: &str,
        ctx: &WorkflowRunContext,
    ) -> Result<NodeTurn, BridgeError> {
        self.checkout_observed(
            wf_id,
            node,
            _run_id,
            ctx,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
        )
        .await
    }

    async fn checkout_observed(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        _run_id: &str,
        _ctx: &WorkflowRunContext,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<NodeTurn, BridgeError> {
        self.checkout_observed_with_overrides(wf_id, node, _run_id, _ctx, None, observer)
            .await
    }

    async fn checkout_observed_with_overrides(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        run_id: &str,
        ctx: &WorkflowRunContext,
        overrides: Option<AgentOverride>,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<NodeTurn, BridgeError> {
        self.checkout_observed_with_overrides_bound(
            wf_id, node, run_id, ctx, overrides, None, observer,
        )
        .await
    }

    async fn checkout_observed_with_overrides_bound(
        &self,
        wf_id: &str,
        node: &WorkflowNode,
        _run_id: &str,
        _ctx: &WorkflowRunContext,
        overrides: Option<AgentOverride>,
        bound: Option<&bridge_core::ports::BoundEntryUseV1>,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<NodeTurn, BridgeError> {
        let child = ContextId::parse(format!(
            "{}::workflow::{}::node::{}",
            self.parent.as_str(),
            wf_id,
            node.id.as_str()
        ))?;
        let completion_observer = observer.clone();
        let turn = self
            .sm
            .checkout_child_bound_turn_observed(
                &self.parent,
                &child,
                node.agent.clone(),
                overrides,
                self.cwd.clone(),
                bound,
                observer,
            )
            .await?;
        Ok(NodeTurn {
            selection: Some((
                turn.agent,
                bridge_core::domain::EffectiveConfig {
                    model: turn.model,
                    effort: turn
                        .effort
                        .as_deref()
                        .map(str::parse)
                        .transpose()
                        .map_err(|reason| BridgeError::ConfigInvalid { reason })?,
                    mode: turn.mode,
                },
            )),
            backend: turn.backend,
            session: turn.session,
            seed: turn.seed,
            cleanup: Box::new(WarmNodeCleanup {
                guard: WarmCompletionGuard::workflow_owner(
                    self.sm.clone(),
                    child,
                    turn.generation,
                    turn.op,
                    turn.expiry_intent,
                    completion_observer,
                ),
            }),
        })
    }
}

#[cfg(test)]
struct WarmNodeCleanup {
    guard: WarmCompletionGuard,
}

#[cfg(test)]
#[async_trait::async_trait]
impl NodeTurnCleanup for WarmNodeCleanup {
    fn arm_exit(&mut self, exit: &NodeTurnExit) {
        self.guard.observe_exit(match exit {
            NodeTurnExit::Normal => WarmCompletionExit::Normal,
            NodeTurnExit::Canceled => WarmCompletionExit::Canceled,
            NodeTurnExit::Error(error) => WarmCompletionExit::Error(error),
        });
    }

    async fn on_exit(self: Box<Self>, exit: NodeTurnExit) {
        let _ = self.finish(exit).await;
    }

    async fn on_exit_observed(
        self: Box<Self>,
        exit: NodeTurnExit,
        _observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<(), BridgeError> {
        self.finish(exit).await
    }
}

#[cfg(test)]
impl WarmNodeCleanup {
    async fn finish(mut self: Box<Self>, exit: NodeTurnExit) -> Result<(), BridgeError> {
        self.arm_exit(&exit);
        let WarmNodeCleanup { guard } = *self;
        guard.complete().await.map(|_| ())
    }
}

/// Fan-out variant of [`resolve_configure_bind`]: resolve the local agent, apply
/// its effective config, and return the `(backend, lease)` so the fan-out producer
/// can HOLD them for the source's lifetime — the same instance drives the prompt
/// AND the cancel, and the lease keeps the slot from retiring mid-fan-out. Unlike
/// the single-source path it does NOT insert a [`TaskBinding`]: a fan-out task is
/// not a follow-up-local task, so it has no binding-driven follow-up to serve.
async fn resolve_for_fanout(
    srv: &InboundServer,
    agent_id: &AgentId,
    owner: bridge_core::ids::AttemptIdentity,
    session: &SessionId,
    overrides: Option<&AgentOverride>,
    session_cwd: Option<SessionCwd>,
    observer: Arc<dyn DiagnosticObserver>,
) -> Result<
    (
        Arc<dyn AgentBackend>,
        Box<dyn Lease>,
        Option<bridge_core::translator::PreparedAccountingTurnV1>,
    ),
    bridge_core::translator::AccountingFailureV1,
> {
    let bound = srv.registry().bind_entry_use(agent_id);
    let missing_bound_agent = bound.is_none() && srv.registry().supports_admitted_resolution();
    let usage = match &bound {
        Some(bound) => {
            srv.coordinator()
                .prepare_usage_selection_with_billing(
                    owner,
                    agent_id.as_str().into(),
                    Some(effective_config(&bound.entry, overrides)),
                    "fanout_local",
                    Some(srv.local_source_label.clone()),
                    bound.billing_snapshot(),
                )
                .await?
        }
        None if missing_bound_agent => {
            srv.coordinator()
                .prepare_usage_selection_with_billing(
                    owner,
                    agent_id.as_str().into(),
                    None,
                    "fanout_local",
                    Some(srv.local_source_label.clone()),
                    None,
                )
                .await?
        }
        None => {
            srv.coordinator()
                .prepare_usage(
                    owner,
                    agent_id,
                    overrides,
                    None,
                    "fanout_local",
                    Some(srv.local_source_label.clone()),
                )
                .await?
        }
    };
    let result = async {
        let resolved = match &bound {
            Some(bound) => srv.registry().resolve_bound_entry(bound, observer).await?,
            None if missing_bound_agent => {
                return Err(BridgeError::UnknownAgent {
                    id: agent_id.as_str().into(),
                });
            }
            None => srv.registry().resolve_observed(agent_id, observer).await?,
        };
        let eff = effective_config(&resolved.entry, overrides);
        if usage.as_ref().is_some_and(|u| {
            !u.matches_config(&eff.model, &eff.effort.map(effort_to_string), &eff.mode)
        }) {
            return Err(BridgeError::ConfigMismatch {
                field: "accounting selection",
            });
        }
        resolved
            .backend
            .configure_session(
                session,
                &SessionSpec {
                    config: eff,
                    cwd: session_cwd,
                },
            )
            .await?;
        Ok((resolved.backend, resolved.lease))
    }
    .await;
    let ((backend, lease), usage) =
        bridge_core::translator::settle_usage_preparation_v1(result.map_err(Into::into), usage)
            .await?;
    Ok((backend, lease, usage))
}

/// Resolve the backend to cancel a LOCAL task — binding-driven (T11). If the task has
/// a live [`TaskBinding`] (created by its first message), cancel THAT exact instance
/// — the one driving the task — so a multi-agent or post-reload cancel never hits the
/// WRONG backend (the spec-critical property the default-fallback violated).
///
/// When no `TaskBinding` exists, the function resolves the **registry default** agent
/// as a fallback (calls `registry.default_id()` then `registry.resolve()`). This
/// covers two legitimate no-binding cases: (1) a cancel that arrives after the binding
/// was already evicted (the task completed/failed/was-canceled and is no longer a live
/// local task), and (2) a fan-out task's Kiro cancel, which never creates a
/// `TaskBinding` (fan-out uses `resolve_for_fanout` instead). There is no store
/// read here — the fallback goes directly to the registry.
///
/// // TODO(3d): In 3b a `Fanout` route's local agent IS always the registry default
/// // (`local_agent_id` returns `default_id()` for any non-Local target, and the
/// // router returns `RouteTarget::Fanout` for fan-out tasks). So resolving the
/// // registry default here cancels the correct backend. When Increment 3d adds
/// // fan-out across NON-default registered agents, a fan-out cancel must target the
/// // specific instance that drove each source (e.g. via the held backend from
/// // `resolve_for_fanout`, or a per-source binding), NOT the registry default —
/// // otherwise it cancels the wrong backend for any non-default fan-out leg.
///
/// Returns the backend WITH a registry lease the caller must hold until its `cancel` completes:
/// the binding's lease (co-held, so a concurrent producer-exit eviction cannot drop the last
/// one) or the fallback resolution's own lease. Without it the slot could reach zero leases —
/// and be idle-retired — while the cancel is still driving the backend.
async fn cancel_backend_for(
    srv: &InboundServer,
    task: &TaskId,
) -> Result<(Arc<dyn AgentBackend>, Arc<dyn Lease>, Option<SessionId>), BridgeError> {
    let bindings = srv.bindings().lock().await;
    if let Some(pending) = srv.pending_cold.lock().unwrap().get(task) {
        pending.abort.cancel();
        return Ok((
            pending.backend.clone(),
            pending.lease.clone(),
            Some(pending.session.clone()),
        ));
    }
    if let Some(binding) = bindings.get(task) {
        let target = (
            binding.backend.clone(),
            binding.lease.clone(),
            Some(binding.session.clone()),
        );
        let control = binding.abort.clone();
        drop(bindings);
        if let Some(control) = control {
            control.cancel().await;
        }
        return Ok(target);
    }
    drop(bindings);
    // Fallback: no binding exists — resolve the registry default agent.
    // See function doc for the two legitimate no-binding cases this covers.
    let default = srv.registry().default_id();
    let resolved = srv.registry().resolve(&default).await?;
    Ok((resolved.backend, Arc::from(resolved.lease), None))
}

// ---- axum handlers ----

/// `GET /.well-known/agent-card.json` -> the Agent Card as JSON.
async fn serve_card(State(srv): State<Arc<InboundServer>>) -> Response {
    let workflow_ids: Vec<&str> = srv.workflows().keys().map(|k| k.as_str()).collect();
    let mcp = srv.registry().mcp_advertisement();
    let catalog = srv.model_catalog.load();
    Json(agent_card(&srv.base_url, &workflow_ids, &mcp, &catalog)).into_response()
}

fn unauthorized_bearer_response() -> Response {
    // Trace-only (both callers are in `trace_authorize`). Keep the trace header invariant
    // uniform: 401s carry nosniff too, alongside WWW-Authenticate.
    let mut response = (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
    )
        .into_response();
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}

fn trace_json_response(status: StatusCode, body: serde_json::Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}

/// Returns the 413 response AND its serialized JSON body length, so the audit line
/// records the real response size rather than 0.
fn trace_too_large_response(
    kind: &'static str,
    bytes: u64,
    events: Option<u64>,
) -> (Response, usize) {
    let body = serde_json::json!({
        "error": "trace payload too large",
        "kind": kind,
        "bytes": bytes,
        "events": events,
    });
    let body_len = serde_json::to_vec(&body).map(|v| v.len()).unwrap_or(0);
    (
        trace_json_response(StatusCode::PAYLOAD_TOO_LARGE, body),
        body_len,
    )
}

fn trace_ndjson_response(body: String) -> Response {
    let len = body.len().to_string();
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CONTENT_LENGTH, len.as_str()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        header::HeaderValue::from_str(&len).unwrap(),
    );
    response
}

fn trace_text_response(body: String) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

fn trace_empty_response(status: StatusCode) -> Response {
    // Keep the header invariant uniform across ALL trace responses (success and
    // error/disabled/empty), so no trace path is ever served without nosniff.
    let mut response = status.into_response();
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}

fn trace_error_response(status: StatusCode) -> Response {
    trace_empty_response(status)
}

fn trace_authorize(
    srv: &InboundServer,
    headers: &HeaderMap,
) -> Result<bridge_core::domain::AuthContext, Box<Response>> {
    if !srv.trace_config.enabled {
        return Err(Box::new(trace_error_response(StatusCode::NOT_FOUND)));
    }
    let Some(token) = bearer_token(headers) else {
        return Err(Box::new(unauthorized_bearer_response()));
    };
    srv.auth
        .authorize(&InboundRequest::with_token(&token))
        .map_err(|_| Box::new(unauthorized_bearer_response()))
}

fn audit_trace_fetch(
    caller: &str,
    route: &'static str,
    task_id: Option<&str>,
    turn_id: Option<&str>,
    node: Option<&str>,
    status: StatusCode,
    bytes: usize,
) {
    tracing::info!(
        caller = caller,
        route = route,
        task_id = task_id,
        turn_id = turn_id,
        node = node,
        status = status.as_u16(),
        bytes = bytes as u64,
        "trace_fetch"
    );
}

#[derive(serde::Serialize)]
struct TurnLogRowDto {
    turn_id: String,
    session_id: String,
    task_id: Option<String>,
    workflow: Option<String>,
    node: Option<String>,
    attempt: u32,
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    prompt_id: Option<String>,
    started_ms: Option<i64>,
    completed_ms: Option<i64>,
    latency_ms: Option<u64>,
    ttft_ms: Option<u64>,
    outcome: Option<String>,
    failure_class: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    thought_tokens: Option<u64>,
    cached_read_tokens: Option<u64>,
    cached_write_tokens: Option<u64>,
    cost_amount: Option<f64>,
    cost_currency: Option<String>,
    traceparent: Option<String>,
}

impl From<bridge_core::task_store::TurnLogRow> for TurnLogRowDto {
    fn from(row: bridge_core::task_store::TurnLogRow) -> Self {
        Self {
            turn_id: row.turn_id.as_str().to_string(),
            session_id: row.session_id.as_str().to_string(),
            task_id: row.task_id.map(|t| t.as_str().to_string()),
            workflow: row.workflow,
            node: row.node,
            attempt: row.attempt,
            agent: row.agent,
            model: row.model,
            effort: row.effort,
            mode: row.mode,
            prompt_id: row.prompt_id,
            started_ms: row.started_ms,
            completed_ms: row.completed_ms,
            latency_ms: row.latency_ms,
            ttft_ms: row.ttft_ms,
            outcome: row.outcome,
            failure_class: row.failure_class,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            thought_tokens: row.thought_tokens,
            cached_read_tokens: row.cached_read_tokens,
            cached_write_tokens: row.cached_write_tokens,
            cost_amount: row.cost_amount,
            cost_currency: row.cost_currency,
            traceparent: row.traceparent.map(|tp| tp.to_header_value()),
        }
    }
}

async fn turn_row(
    State(srv): State<Arc<InboundServer>>,
    Path(turn_id_raw): Path<String>,
    headers: HeaderMap,
) -> Response {
    let mut caller = "unauthenticated".to_string();
    let response = match trace_authorize(&srv, &headers) {
        Ok(auth) => {
            caller = auth.caller_id().as_str().to_string();
            let turn_id = match bridge_core::ids::TurnId::parse(turn_id_raw.clone()) {
                Ok(id) => id,
                Err(_) => {
                    let response = trace_error_response(StatusCode::NOT_FOUND);
                    audit_trace_fetch(
                        &caller,
                        "turn_row",
                        None,
                        Some(&turn_id_raw),
                        None,
                        StatusCode::NOT_FOUND,
                        0,
                    );
                    return response;
                }
            };
            match srv.task_store().turn_log_row(&turn_id).await {
                Ok(Some(row)) => {
                    let body = serde_json::to_value(TurnLogRowDto::from(row))
                        .unwrap_or_else(|_| serde_json::json!({ "error": "serialization failed" }));
                    let bytes = serde_json::to_vec(&body).map(|b| b.len()).unwrap_or(0);
                    let response = trace_json_response(StatusCode::OK, body);
                    audit_trace_fetch(
                        &caller,
                        "turn_row",
                        None,
                        Some(turn_id.as_str()),
                        None,
                        StatusCode::OK,
                        bytes,
                    );
                    return response;
                }
                Ok(None) => trace_error_response(StatusCode::NOT_FOUND),
                Err(_) => trace_error_response(StatusCode::INTERNAL_SERVER_ERROR),
            }
        }
        Err(response) => *response,
    };

    let status = response.status();
    audit_trace_fetch(
        &caller,
        "turn_row",
        None,
        Some(&turn_id_raw),
        None,
        status,
        0,
    );
    response
}

async fn task_journal_jsonl(
    State(srv): State<Arc<InboundServer>>,
    Path(task_id_raw): Path<String>,
    headers: HeaderMap,
) -> Response {
    let mut caller = "unauthenticated".to_string();
    let _auth = match trace_authorize(&srv, &headers) {
        Ok(auth) => {
            caller = auth.caller_id().as_str().to_string();
            auth
        }
        Err(response) => {
            let status = response.status();
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(&task_id_raw),
                None,
                None,
                status,
                0,
            );
            return *response;
        }
    };

    let task_id = match TaskId::parse(task_id_raw.clone()) {
        Ok(id) => id,
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(&task_id_raw),
                None,
                None,
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
    };

    let rec = match srv.task_store().get(&task_id).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::INTERNAL_SERVER_ERROR,
                0,
            );
            return trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    match srv
        .task_store()
        .journal_jsonl_bounded(
            &task_id,
            srv.trace_config.journal_max_events,
            srv.trace_config.journal_max_bytes,
        )
        .await
    {
        Ok(bridge_core::task_store::JournalRead::Body {
            jsonl,
            events,
            bytes,
        }) => {
            if events == 0 && rec.status.is_terminal() {
                audit_trace_fetch(
                    &caller,
                    "task_journal_jsonl",
                    Some(task_id.as_str()),
                    None,
                    None,
                    StatusCode::NOT_FOUND,
                    0,
                );
                return trace_empty_response(StatusCode::NOT_FOUND);
            }
            let response = trace_ndjson_response(jsonl);
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::OK,
                bytes as usize,
            );
            response
        }
        Ok(bridge_core::task_store::JournalRead::TooLarge { events, bytes }) => {
            let (response, body_len) = trace_too_large_response("journal", bytes, Some(events));
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::PAYLOAD_TOO_LARGE,
                body_len,
            );
            response
        }
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_journal_jsonl",
                Some(task_id.as_str()),
                None,
                None,
                StatusCode::INTERNAL_SERVER_ERROR,
                0,
            );
            trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn task_artifact(
    State(srv): State<Arc<InboundServer>>,
    Path((task_id_raw, node_raw)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let mut caller = "unauthenticated".to_string();
    let _auth = match trace_authorize(&srv, &headers) {
        Ok(auth) => {
            caller = auth.caller_id().as_str().to_string();
            auth
        }
        Err(response) => {
            let status = response.status();
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(&task_id_raw),
                None,
                Some(&node_raw),
                status,
                0,
            );
            return *response;
        }
    };

    let task_id = match TaskId::parse(task_id_raw.clone()) {
        Ok(id) => id,
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(&task_id_raw),
                None,
                Some(&node_raw),
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
    };
    let node = match bridge_core::ids::NodeId::parse(node_raw.clone()) {
        Ok(node) => node,
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(&node_raw),
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
    };

    let rec = match srv.task_store().get(&task_id).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::NOT_FOUND,
                0,
            );
            return trace_empty_response(StatusCode::NOT_FOUND);
        }
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::INTERNAL_SERVER_ERROR,
                0,
            );
            return trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    let allowed = if let Some(spec_json) = rec.workflow_spec_json.as_deref() {
        match bridge_coordinator::detached::workflow_spec_node_ids(spec_json) {
            Ok(nodes) => nodes.contains(&node),
            Err(_) => false,
        }
    } else {
        match srv.task_store().node_checkpoint_nodes(&task_id).await {
            Ok(nodes) => nodes.iter().any(|candidate| candidate == &node),
            Err(_) => {
                audit_trace_fetch(
                    &caller,
                    "task_artifact",
                    Some(task_id.as_str()),
                    None,
                    Some(node.as_str()),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    0,
                );
                return trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    };

    if !allowed {
        audit_trace_fetch(
            &caller,
            "task_artifact",
            Some(task_id.as_str()),
            None,
            Some(node.as_str()),
            StatusCode::NOT_FOUND,
            0,
        );
        return trace_empty_response(StatusCode::NOT_FOUND);
    }

    match srv
        .task_store()
        .node_checkpoint_output(&task_id, &node, srv.trace_config.artifact_max_bytes)
        .await
    {
        Ok(Some(bridge_core::task_store::NodeCheckpointOutput::Found {
            output, bytes, ..
        })) => {
            let response = trace_text_response(output);
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::OK,
                bytes as usize,
            );
            response
        }
        Ok(Some(bridge_core::task_store::NodeCheckpointOutput::TooLarge { bytes })) => {
            let (response, body_len) = trace_too_large_response("artifact", bytes, None);
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::PAYLOAD_TOO_LARGE,
                body_len,
            );
            response
        }
        Ok(None) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::NOT_FOUND,
                0,
            );
            trace_empty_response(StatusCode::NOT_FOUND)
        }
        Err(_) => {
            audit_trace_fetch(
                &caller,
                "task_artifact",
                Some(task_id.as_str()),
                None,
                Some(node.as_str()),
                StatusCode::INTERNAL_SERVER_ERROR,
                0,
            );
            trace_empty_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Point-in-time operational snapshot returned by `GET /admin/drain` and `POST /admin/drain`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DrainStatus {
    pub draining: bool,
    pub drained: bool,
    pub exit_when_drained: bool,
    pub active_admissions: usize,
    pub in_flight_sessions: usize,
    pub idle_sessions: usize,
    pub warm_sessions: usize,
    pub cleanup_failed_sessions: usize,
    pub active_workflows: usize,
    pub active_batches: usize,
    pub working_tasks: usize,
    pub task_store_error: bool,
}

fn default_true() -> bool {
    true
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AdminDrainRequest {
    #[serde(default = "default_true")]
    exit_when_drained: bool,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorize_admin_http(srv: &InboundServer, headers: &HeaderMap) -> Result<(), StatusCode> {
    let Some(token) = bearer_token(headers) else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    match &srv.admin_token {
        AdminTokenPolicy::DenyAll => Err(StatusCode::UNAUTHORIZED),
        AdminTokenPolicy::Required(expected) => {
            if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                Ok(())
            } else {
                Err(StatusCode::UNAUTHORIZED)
            }
        }
        AdminTokenPolicy::None => srv
            .auth
            .authorize(&InboundRequest::with_token(&token))
            .map(|_| ())
            .map_err(|_| StatusCode::UNAUTHORIZED),
    }
}

fn authorize_admin_rpc(srv: &InboundServer, headers: &HeaderMap) -> Result<(), BridgeError> {
    match &srv.admin_token {
        AdminTokenPolicy::DenyAll => Err(BridgeError::AuthRequired {
            request_id: "admin-auth".into(),
        }),
        AdminTokenPolicy::Required(expected) => {
            let Some(token) = bearer_token(headers) else {
                return Err(BridgeError::AuthRequired {
                    request_id: "admin-auth".into(),
                });
            };
            if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                Ok(())
            } else {
                Err(BridgeError::AuthRequired {
                    request_id: "admin-auth".into(),
                })
            }
        }
        AdminTokenPolicy::None => authorize_headers(srv, headers),
    }
}

async fn session_list_payload(srv: &InboundServer) -> Value {
    let sessions = srv.coordinator().list_sessions().await;
    let in_flight_count = sessions.iter().filter(|s| s.in_flight).count();
    json!({
        "draining": srv.drain.is_draining(),
        "count": sessions.len(),
        "inFlightCount": in_flight_count,
        "sessions": sessions,
    })
}

async fn admin_sessions(State(srv): State<Arc<InboundServer>>, headers: HeaderMap) -> Response {
    if let Err(status) = authorize_admin_http(&srv, &headers) {
        return status.into_response();
    }
    (StatusCode::OK, Json(session_list_payload(&srv).await)).into_response()
}

async fn admin_drain_status(State(srv): State<Arc<InboundServer>>, headers: HeaderMap) -> Response {
    if let Err(status) = authorize_admin_http(&srv, &headers) {
        return status.into_response();
    }
    (StatusCode::OK, Json(srv.drain_status().await)).into_response()
}

async fn admin_drain_start(
    State(srv): State<Arc<InboundServer>>,
    req: axum::extract::Request,
) -> Response {
    // Authenticate BEFORE reading the request body so unauthenticated oversized requests return
    // 401 rather than leaking body-limit 413 responses.
    if let Err(status) = authorize_admin_http(&srv, req.headers()) {
        return status.into_response();
    }
    let body = match axum::body::to_bytes(req.into_body(), 4096).await {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    let parsed_req = if body.is_empty() {
        AdminDrainRequest {
            exit_when_drained: true,
        }
    } else {
        let raw_val = match serde_json::from_slice::<Value>(&body) {
            Ok(v) if v.is_object() => v,
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "invalid drain request body" })),
                )
                    .into_response();
            }
        };
        match serde_json::from_value::<AdminDrainRequest>(raw_val) {
            Ok(parsed) => parsed,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "invalid drain request body" })),
                )
                    .into_response();
            }
        }
    };
    srv.start_drain(parsed_req.exit_when_drained);
    (StatusCode::OK, Json(srv.drain_status().await)).into_response()
}

fn draining_response(id: Value) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(axum::http::header::RETRY_AFTER, "5")],
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32003,
                "message": "server is draining; not accepting new work",
                "data": { "reason": "server_draining" },
            }
        })),
    )
        .into_response()
}

async fn metrics(State(srv): State<Arc<InboundServer>>, headers: HeaderMap) -> Response {
    let Some(endpoint) = srv.metrics_endpoint.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(token) = bearer_token(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if srv
        .auth
        .authorize(&InboundRequest::with_token(&token))
        .is_err()
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    match endpoint.render() {
        Ok(body) => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4",
            )],
            body,
        )
            .into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "metrics exposition failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `POST /` -> the JSON-RPC dispatch surface.
async fn jsonrpc(
    State(srv): State<Arc<InboundServer>>,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    let req = body.0;
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    match method {
        m if m == methods::SEND_STREAMING_MESSAGE => stream_message(srv, headers, id, params).await,
        m if m == methods::SUBSCRIBE_TO_TASK => subscribe_to_task(srv, headers, id, params).await,
        m if m == methods::SEND_MESSAGE => unary_message(srv, headers, id, params).await,
        m if m == methods::CANCEL_TASK => cancel_task(srv, headers, id, params).await,
        m if m == methods::GET_TASK => get_task(srv, headers, id, params).await,
        m if m == methods::LIST_TASKS => list_tasks(srv, headers, id, params).await,
        "AttemptStatus" => attempt_status_rpc(srv, headers, id, params).await,
        "TaskLiveness" => task_liveness_rpc(srv, headers, id, params).await,
        "SessionHandoffPreview" => {
            let (auth, ctx) = match authenticate_headers(&srv, &headers)
                .and_then(|a| context_id_arg(&params).map(|c| (a, c)))
            {
                Ok(pair) => pair,
                Err(e) => return bridge_err_to_jsonrpc(id, &e),
            };
            match srv
                .session_manager()
                .handoff_preview(&ctx, auth.caller_id())
                .await
            {
                Ok(seed) => jsonrpc_ok(id, json!({"seed":seed})),
                Err(e) => bridge_err_to_jsonrpc(id, &e),
            }
        }
        "SessionList" => session_list(srv, headers, id).await,
        "SessionStatus" => session_status(srv, headers, id, params).await,
        "SessionInject" => session_inject(srv, headers, id, params).await,
        "SessionPermit" => session_permit(srv, headers, id, params).await,
        "SessionRelease" => session_release(srv, headers, id, params).await,
        "SessionCancel" => session_cancel(srv, headers, id, params).await,
        "SessionClear" => session_clear(srv, headers, id, params).await,
        "SessionCompact" => session_compact(srv, headers, id, params).await,
        // bridge-private batch RPCs (not A2A-spec methods)
        "RunBatch" => run_batch_rpc(srv, headers, id, params).await,
        "BatchStatus" => batch_status_rpc(srv, headers, id, params).await,
        "BatchList" => batch_list_rpc(srv, headers, id, params).await,
        "CancelBatch" => cancel_batch_rpc(srv, headers, id, params).await,
        "" => jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "missing method"),
        _ => jsonrpc_err(id, JSONRPC_METHOD_NOT_FOUND, "method not found"),
    }
}

/// Streaming path: gate, then stream translator events as SSE with a final flush.
async fn stream_message(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    let routed = match srv.gate(&headers, &params) {
        Ok(r) => r,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    let Some(admission) = srv.drain.try_admit() else {
        return draining_response(id);
    };
    if matches!(routed.target, RouteTarget::Delegate)
        || (srv.coordinator().has_budget_policy()
            && routed.context_id.is_none()
            && matches!(routed.target, RouteTarget::Local(_))
            && srv.bindings().lock().await.contains_key(&routed.task))
    {
        if let Err(error) = srv.coordinator().refuse_governed_unsupported_route() {
            return bridge_err_to_jsonrpc(id, &error);
        }
    }
    // Identity is mandatory for served workflow submission, but ordinary bridge-to-bridge
    // streaming delegation is not the direct-unary safety surface and remains wire-compatible.
    let supplied_identity = if matches!(&routed.target, RouteTarget::Workflow(_)) {
        match attempt_identity_from_params(&params, true) {
            Ok(identity) => Some(identity),
            Err(error) => return identity_refusal_response(id, &error, &params),
        }
    } else {
        None
    };
    if supplied_identity
        .as_ref()
        .is_some_and(|identity| routed.task.as_str() != identity.execution_id.as_str())
    {
        return identity_refusal_response(
            id,
            &BridgeError::InvalidRequest {
                field: "routed taskId/execution_id mismatch",
            },
            &params,
        );
    }

    let stream_owner = if supplied_identity.is_some() {
        supplied_identity.clone().unwrap()
    } else if params
        .pointer("/message/metadata/a2a-bridge.execution_id")
        .is_some()
    {
        match attempt_identity_from_params(&params, false) {
            Ok(owner) => owner,
            Err(error) => return bridge_err_to_jsonrpc(id, &error),
        }
    } else {
        match bridge_core::ids::AttemptIdentity::initial() {
            Ok(owner) => owner,
            Err(error) => return bridge_err_to_jsonrpc(id, &error),
        }
    };

    // A2A workflow streaming is an adapter over the same durable owner as
    // detached unary/MCP submission. The response disconnect never owns or
    // cancels execution; replay comes from the task journal and progress hub.
    if let RouteTarget::Workflow(workflow_id) = &routed.target {
        let identity = supplied_identity
            .clone()
            .expect("workflow identity was required above");
        let input = routed
            .parts
            .iter()
            .map(|part| part.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let op = bridge_coordinator::params::OpParams {
            workflow: Some(workflow_id.as_str().to_owned()),
            skill: None,
            input,
            context: routed.context_id.clone(),
            fork_from: None,
            handoff_from: None,
            agent: None,
            model: None,
            effort: None,
            mode: None,
            cwd: routed
                .session_cwd
                .as_ref()
                .map(|cwd| cwd.as_str().to_owned()),
        };
        let locator = match srv
            .coordinator()
            .run_workflow_with_identity(op, identity)
            .await
        {
            Ok(locator) => locator,
            Err(error) => return bridge_err_to_jsonrpc(id, &error),
        };
        return durable_workflow_a2a_sse_response(&srv, &locator.task_id, id).await;
    }

    if routed.context_id.is_none()
        && matches!(routed.target, RouteTarget::Local(_))
        && !srv.bindings().lock().await.contains_key(&routed.task)
        && matches!(srv.store.session_for(&routed.task).await, Ok(None))
    {
        let agent = local_agent_id(&srv, &routed.target);
        if let Some(routing) = srv.coordinator().freeze_direct_fallback(
            &agent,
            &routed.overrides.clone().unwrap_or_default(),
            routed.session_cwd.as_ref(),
        ) {
            let (fingerprint, complete) = srv.coordinator().direct_workload_fingerprint(
                &agent,
                routed.overrides.as_ref(),
                "a2a_local",
            );
            let history = match srv
                .coordinator()
                .admit_direct_attempt(
                    stream_owner.clone(),
                    bridge_core::workflow_history::ExecutionSurface::Other,
                    "a2a_stream",
                    fingerprint,
                    complete,
                )
                .await
            {
                Ok(history) => history,
                Err(error) => return bridge_err_to_jsonrpc(id, &error),
            };
            let task = routed.task.as_str().to_owned();
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let producer_admission = admission.child();
            tokio::spawn(async move {
                let _admission = producer_admission;
                let output = ServedEventOutput {
                    tx: Some(tx.clone()),
                    routing: Some(routing),
                    exposed: false,
                    unary_leg: false,
                    streaming_leg: false,
                    client_tx: None,
                    fallback_control: None,
                };
                // Dropping the driver drops pending-cold ownership and its exact binding guard.
                tokio::select! {
                    biased;
                    _ = tx.closed() => {},
                    _ = route_admitted_message(srv, id, params, routed, stream_owner, Some(history), output) => {},
                }
            });
            return Sse::new(sse_event_stream_guarded(
                rx,
                task.clone(),
                task,
                Some(admission),
            ))
            .keep_alive(KeepAlive::default())
            .into_response();
        }
    }

    if matches!(routed.target, RouteTarget::Fanout)
        && routed.context_id.is_none()
        && !srv.bindings().lock().await.contains_key(&routed.task)
        && matches!(srv.store.session_for(&routed.task).await, Ok(None))
    {
        let agent = local_agent_id(&srv, &routed.target);
        if let Some(routing) = srv.coordinator().freeze_direct_fallback(
            &agent,
            &routed.overrides.clone().unwrap_or_default(),
            routed.session_cwd.as_ref(),
        ) {
            if let Err(error) = srv.coordinator().refuse_governed_unsupported_route() {
                return bridge_err_to_jsonrpc(id, &error);
            }
            let (fingerprint, complete) = srv.coordinator().direct_workload_fingerprint(
                &agent,
                routed.overrides.as_ref(),
                "a2a_fanout",
            );
            let history = match srv
                .coordinator()
                .admit_direct_attempt(
                    stream_owner.clone(),
                    bridge_core::workflow_history::ExecutionSurface::Other,
                    "a2a_stream",
                    fingerprint,
                    complete,
                )
                .await
            {
                Ok(history) => history,
                Err(error) => return identity_refusal_response(id, &error, &params),
            };
            let task = routed.task.as_str().to_owned();
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let producer_admission = admission.child();
            tokio::spawn(async move {
                let _admission = producer_admission;
                fallback_fanout(
                    srv,
                    id,
                    routed,
                    stream_owner,
                    Some(history),
                    routing,
                    Some(tx),
                )
                .await;
            });
            return Sse::new(sse_event_stream_guarded(
                rx,
                task.clone(),
                task,
                Some(admission),
            ))
            .keep_alive(KeepAlive::default())
            .into_response();
        }
    }

    let governed = srv.coordinator().has_budget_policy();
    let mut history = None;
    let preparation = if matches!(routed.target, RouteTarget::Fanout) {
        srv.coordinator().refuse_governed_unsupported_route()
    } else if (governed
        || routed.handoff_from.is_some()
        || (routed.context_id.is_some()
            && routed.fork_from.is_none()
            && srv.coordinator().retained_chain_enabled()))
        && matches!(routed.target, RouteTarget::Local(_))
    {
        srv.coordinator()
            .admit_direct_attempt(
                stream_owner.clone(),
                bridge_core::workflow_history::ExecutionSurface::Other,
                "a2a_stream",
                bridge_core::workflow_history::fingerprint_workload_shape(b"a2a_stream"),
                false,
            )
            .await
            .map(|handle| history = Some(handle))
    } else {
        Ok(())
    };

    // The SSE producer feeds events into an mpsc channel; the response stream
    // owns no borrowed references. Both the local and delegate paths reuse this
    // exact channel -> SSE wiring (DRY).
    // Task→session mappings are written only after preparation/dispatch succeeds
    // (local warm on Ok(dispatch), local cold under the binding lock, delegate/
    // fanout right before spawning) so failed preparation never leaves a mapping.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, BridgeError>>(64);
    let task_id_str = routed.task.as_str().to_owned();
    let context_id_str = routed
        .context_id
        .as_ref()
        .map(|c| c.as_str().to_string())
        .unwrap_or_else(|| task_id_str.clone());

    if let Err(error) = preparation {
        let _ = tx.send(Err(error)).await;
        let _ = tx.send(Ok(Event::terminal(TaskOutcome::Failed))).await;
        return Sse::new(sse_event_stream_guarded(
            rx,
            task_id_str,
            context_id_str,
            Some(admission),
        ))
        .keep_alive(KeepAlive::default())
        .into_response();
    }
    let producer_admission = admission.child();
    match routed.target {
        RouteTarget::Local(_) => {
            // Bind-before-spawn: resolve+configure+bind (or reuse a follow-up binding)
            // in the handler so the binding exists the instant the producer starts —
            // a follow-up or cancel can never race an async bind window. On a
            // resolve/configure failure (e.g. unknown agent) emit a terminal Failed
            // SSE frame rather than a JSON-RPC error (streaming has already committed
            // to an SSE response).
            let agent_id = local_agent_id(&srv, &routed.target);
            let diagnostic = direct_diagnostic_observer();
            let srv = srv.clone();
            let prepare = async move {
                let dispatch = Box::pin(accounted_local_dispatch(
                    &srv,
                    &agent_id,
                    &routed,
                    diagnostic.clone(),
                    stream_owner.clone(),
                    governed.then_some(&tx),
                    None,
                ))
                .await;
                match dispatch {
                    Ok(dispatch) => {
                        if routed.context_id.is_some() {
                            let _ = srv.store.put(&routed.task, &dispatch.session).await;
                        }
                        spawn_local_producer(
                            &srv,
                            routed,
                            dispatch,
                            diagnostic,
                            tx,
                            history,
                            Some(producer_admission),
                        )
                    }
                    Err(e) => {
                        tokio::spawn(async move {
                            let _admission = producer_admission;
                            let e =
                                bridge_coordinator::Coordinator::finish_direct_preparation_failure(
                                    history.as_mut(),
                                    e,
                                    governed,
                                )
                                .await;
                            let outcome = if e.preparation_exit
                                == bridge_core::translator::AccountingPreparationExitV1::Canceled
                                && e.persistence.is_none()
                            {
                                TaskOutcome::Canceled
                            } else {
                                let _ = tx.send(Err(e.surfaced_error())).await;
                                TaskOutcome::Failed
                            };
                            let _ = tx.send(Ok(Event::terminal(outcome))).await;
                        });
                    }
                };
            };
            if governed {
                tokio::spawn(prepare);
            } else {
                prepare.await;
            }
        }
        RouteTarget::Delegate => {
            if !governed {
                let _ = srv.store.put(&routed.task, &routed.session).await;
            }
            spawn_delegate_producer(&srv, routed, tx, Some(producer_admission))
        }
        RouteTarget::Fanout => {
            if !governed {
                let _ = srv.store.put(&routed.task, &routed.session).await;
            }
            spawn_fanout_producer(&srv, routed, tx, stream_owner, Some(producer_admission))
        }
        RouteTarget::Workflow(_) => unreachable!("workflow routes use the durable owner above"),
    }

    let sse_stream = sse_event_stream_guarded(rx, task_id_str, context_id_str, Some(admission));
    Sse::new(sse_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn workflow_progress_events(kind: &crate::reattach::FrameKind) -> Vec<Event> {
    match kind {
        crate::reattach::FrameKind::AttemptLocator {
            execution_id,
            attempt_id,
            ordinal,
            parent_attempt_id: _,
        } => vec![Event::status(format!(
            "attempt_locator{{execution_id={execution_id},attempt_id={attempt_id},ordinal={ordinal}}}"
        ))],
        crate::reattach::FrameKind::TelemetryUnavailable { reason } => {
            vec![Event::status(format!(
                "telemetry_unavailable{{reason={}}}",
                reason.as_str()
            ))]
        }
        crate::reattach::FrameKind::NodeStarted { node, selection } => {
            let mut event = Event::status(format!("node {node} started"))
                .with_metadata("a2a-bridge.node", node.clone());
            if let Some(selection) = selection {
                event = event.with_metadata("a2a-bridge.configured-selection", serde_json::json!(selection));
            }
            vec![event]
        }
        crate::reattach::FrameKind::NodeFinished {
            node,
            ok,
            terminal_json,
            policy_trigger_json,
            ..
        } => {
            let mut event = Event::status(format!(
                "node {node} {}",
                if *ok { "ok" } else { "failed" }
            ))
            .with_metadata("a2a-bridge.node", node.clone());
            if let Some(terminal_json) = terminal_json {
                event = event.with_metadata(
                    "a2a-bridge.node-terminal",
                    terminal_json.clone(),
                );
            }
            if let Some(policy_trigger_json) = policy_trigger_json {
                event = event.with_metadata(
                    "a2a-bridge.policy-trigger",
                    policy_trigger_json.clone(),
                );
            }
            vec![event]
        }
        crate::reattach::FrameKind::Terminal { outcome, output } => {
            let (task_outcome, workflow_outcome) = match outcome {
                crate::reattach::TerminalOutcome::Completed => {
                    (TaskOutcome::Completed, "completed")
                }
                crate::reattach::TerminalOutcome::CompletedDegraded => {
                    (TaskOutcome::Completed, "completed_degraded")
                }
                crate::reattach::TerminalOutcome::Failed => (TaskOutcome::Failed, "failed"),
                crate::reattach::TerminalOutcome::Canceled => {
                    (TaskOutcome::Canceled, "canceled")
                }
            };
            vec![
                Event::artifact(output.clone()),
                Event::terminal(task_outcome)
                    .with_metadata("a2a-bridge.workflow-outcome", workflow_outcome),
            ]
        }
        crate::reattach::FrameKind::Plan { .. }
        | crate::reattach::FrameKind::ToolCall { .. }
        | crate::reattach::FrameKind::ToolCallUpdate { .. }
        | crate::reattach::FrameKind::SnapshotComplete => Vec::new(),
    }
}

fn locator_progress_frames(
    locator: Option<&bridge_core::task_store::TaskAttemptLocator>,
    seq: i64,
    phase: crate::reattach::Phase,
) -> Vec<crate::reattach::WorkflowProgressFrame> {
    let Some(locator) = locator else {
        return Vec::new();
    };
    let mut frames = vec![crate::reattach::WorkflowProgressFrame {
        v: 1,
        seq,
        phase: phase.clone(),
        kind: crate::reattach::FrameKind::AttemptLocator {
            execution_id: locator.identity.execution_id.as_str().to_owned(),
            attempt_id: locator.identity.attempt_id.as_str().to_owned(),
            ordinal: locator.identity.ordinal,
            parent_attempt_id: locator
                .identity
                .parent_attempt_id
                .as_ref()
                .map(|attempt| attempt.as_str().to_owned()),
        },
    }];
    if let Some(reason) = locator.telemetry_unavailable {
        frames.push(crate::reattach::WorkflowProgressFrame {
            v: 1,
            seq,
            phase,
            kind: crate::reattach::FrameKind::TelemetryUnavailable { reason },
        });
    }
    frames
}

async fn durable_workflow_a2a_sse_response(
    srv: &Arc<InboundServer>,
    task: &TaskId,
    id: Value,
) -> Response {
    let hub = srv.progress_hubs().lock().await.get(task).cloned();
    let live = hub.as_ref().map(|hub| {
        let receiver = hub.subscribe();
        let terminal_published = hub.terminal_published();
        (receiver, terminal_published)
    });
    let terminal_published_before_snapshot = live
        .as_ref()
        .is_some_and(|(_, terminal_published)| *terminal_published);
    let snapshot = match fold_or_typed_snapshot(srv.task_store(), task).await {
        Ok(snapshot) => snapshot,
        Err(_) => return bridge_err_to_jsonrpc(id, &BridgeError::StoreFailure),
    };
    if live.is_none() && !snapshot.snap.status.is_terminal() {
        return bridge_err_to_jsonrpc(id, &BridgeError::AgentOverloaded);
    }

    let mut replay = locator_progress_frames(
        snapshot.locator.as_ref(),
        locator_snapshot_seq(&snapshot),
        crate::reattach::Phase::Snapshot,
    );
    replay.extend(rich_snapshot_frames(&snapshot.snap, &snapshot.events, None));
    let terminal_snapshot = snapshot.snap.status.is_terminal()
        && (live.is_none() || terminal_published_before_snapshot);
    if terminal_snapshot {
        let outcome = replay_terminal_outcome(&snapshot);
        replay.push(crate::reattach::WorkflowProgressFrame {
            v: 1,
            seq: snapshot.snap.terminal_seq.unwrap_or(snapshot.snap.cut_seq),
            phase: crate::reattach::Phase::Snapshot,
            kind: crate::reattach::FrameKind::Terminal {
                outcome,
                output: snapshot
                    .snap
                    .result
                    .clone()
                    .or(snapshot.snap.error.clone())
                    .unwrap_or_default(),
            },
        });
    }

    let task_id = task.as_str().to_owned();
    let context_id = snapshot
        .locator
        .as_ref()
        .map(|locator| locator.identity.execution_id.as_str().to_owned())
        .unwrap_or_else(|| task_id.clone());
    let snapshot_cut = snapshot.snap.cut_seq;
    let snapshot_telemetry = snapshot
        .locator
        .as_ref()
        .and_then(|locator| locator.telemetry_unavailable);
    let stream = async_stream::stream! {
        for frame in replay {
            for event in workflow_progress_events(&frame.kind) {
                if let Some(event) = event_to_sse(&event, &task_id, &context_id) {
                    yield Ok::<_, std::convert::Infallible>(event);
                }
            }
        }
        if terminal_snapshot {
            return;
        }
        let Some((mut live, _)) = live else {
            return;
        };
        loop {
            match live.recv().await {
                Ok(frame) => {
                    let terminal = matches!(
                        &frame.kind,
                        crate::reattach::FrameKind::Terminal { .. }
                    );
                    let telemetry = matches!(
                        &frame.kind,
                        crate::reattach::FrameKind::TelemetryUnavailable { .. }
                    );
                    let telemetry_replayed = matches!(
                        &frame.kind,
                        crate::reattach::FrameKind::TelemetryUnavailable { reason }
                            if Some(*reason) == snapshot_telemetry
                    );
                    if telemetry_replayed
                        || (frame.seq <= snapshot_cut && !terminal && !telemetry)
                    {
                        continue;
                    }
                    for event in workflow_progress_events(&frame.kind) {
                        if let Some(event) = event_to_sse(&event, &task_id, &context_id) {
                            yield Ok(event);
                        }
                    }
                    if terminal {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    yield Ok(
                        SseEvent::default()
                            .event("error")
                            .data(json!({"retryable": true, "reason": "lagged"}).to_string()),
                    );
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}
/// `SubscribeToTask` handler: auth + A2A-version check, extract `id` (with
/// `taskId` as a lenient alias per I3), parse the `Last-Event-ID` cursor as
/// `Option<i64>`, look up the task in the durable store, return not-found if
/// absent. Does NOT call `gate()` — it never starts a new run.
///
/// Stub: the snapshot/SSE body is filled in by Tasks 8-9; for now returns an
/// immediately-closing empty SSE event-stream so the wire sees a proper
/// `text/event-stream` response.
async fn subscribe_to_task(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    // Auth + version: the same bearer-token + supported-version check `gate()` performs,
    // WITHOUT gate()'s routing (gate() would synthesize a task and start a run).
    let token = bearer_token(&headers);
    let inbound = match token {
        Some(t) => InboundRequest::with_token(&t),
        None => InboundRequest::anon(),
    };
    if let Err(e) = srv.auth.authorize(&inbound) {
        return bridge_err_to_jsonrpc(id, &e);
    }

    // A2A-version check.
    let version = headers
        .get(SVC_PARAM_VERSION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(A2A_PINNED_VERSION);
    if let Err(e) = assert_supported_version(version) {
        return bridge_err_to_jsonrpc(id, &e);
    }

    // I3: read the standard a2a-lf `id` field first; fall back to `taskId` as a
    // lenient alias so old clients that send only `taskId` are not broken.
    let task_str = params["id"].as_str().or_else(|| params["taskId"].as_str());
    let task_str = match task_str {
        Some(s) => s,
        None => {
            return bridge_err_to_jsonrpc(id, &BridgeError::InvalidRequest { field: "id" });
        }
    };

    // Parse the raw string into a bridge-core TaskId (rejects empty strings).
    let task_id = match bridge_core::ids::TaskId::parse(task_str) {
        Ok(t) => t,
        Err(_) => {
            return bridge_err_to_jsonrpc(id, &BridgeError::InvalidRequest { field: "id" });
        }
    };

    // I2 cursor: absent Last-Event-ID → None (not 0); Some(K) → only seq > K.
    let cursor: Option<i64> = headers
        .get("Last-Event-ID")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok());

    // Look up the task in the durable store.  Not found → not-found error (M5: do
    // NOT fall through to gate() and start a new run).
    match srv.task_store().get(&task_id).await {
        Ok(Some(_)) => {
            // The subscribe-first path also owns the brief primary-terminal /
            // summary-finalization interval. With no live hub it falls back to a
            // finite terminal snapshot; with a hub it waits for the finalized
            // terminal projection.
            working_sse_response(&srv, &task_id, cursor, id).await
        }
        Ok(None) => bridge_err_to_jsonrpc(id, &BridgeError::TaskNotFound),
        Err(_) => bridge_err_to_jsonrpc(id, &BridgeError::StoreFailure),
    }
}
/// Durable journal, snapshot-complete, and terminal frames advance
/// Last-Event-ID. Locator and telemetry frames are projections over the same
/// durable cut; assigning them that cut's ID can make a reconnect suppress the
/// terminal. Snapshot-complete remains cursor-bearing but is capped below a
/// following terminal ID; legacy terminals without a durable seq carry no ID.
fn workflow_frame_sse(frame: &crate::reattach::WorkflowProgressFrame) -> SseEvent {
    let event = SseEvent::default().data(serde_json::to_string(frame).unwrap_or_default());
    let projection_only = matches!(
        &frame.kind,
        crate::reattach::FrameKind::AttemptLocator { .. }
            | crate::reattach::FrameKind::TelemetryUnavailable { .. }
    ) || (matches!(&frame.kind, crate::reattach::FrameKind::Terminal { .. })
        && frame.seq <= 0);
    if projection_only {
        event
    } else {
        event.id(frame.seq.to_string())
    }
}

/// Build the FINITE terminal SSE response from a durable snapshot: the
/// cursor-filtered snapshot frames, a `SnapshotComplete` sentinel, and (unless the
/// cursor already covers a known `terminal_seq`) the `Terminal` frame, then close.
///
/// Shared by BOTH the initial-terminal branch (the `get()` already returned a
/// terminal record) AND the I5 terminal-during-snapshot race in the working flow
/// (the post-subscribe snapshot read sees a terminal status). A terminal stream is
/// FINITE — it ends after the Terminal frame, so NO keep-alive (which would be a
/// reader-trap suggesting more may come).
fn terminal_sse_response(snapshot: &FoldedProgressSnapshot, cursor: Option<i64>) -> Response {
    let snap = &snapshot.snap;
    // Durable locator authority is projected on every terminal replay before
    // node/terminal state, including boot-resumed lineage and late telemetry.
    let mut frames = locator_progress_frames(
        snapshot.locator.as_ref(),
        locator_snapshot_seq(snapshot),
        crate::reattach::Phase::Snapshot,
    );
    frames.extend(rich_snapshot_frames(snap, &snapshot.events, cursor));

    // Append Terminal unless the cursor already covers a known terminal seq.
    // SnapshotComplete remains cursor-bearing, but when Terminal follows it the
    // sentinel must use a strictly earlier ID so ID-deduplicating SSE clients
    // cannot suppress the acceptance-critical terminal projection.
    let emit_terminal = snap
        .terminal_seq
        .is_none_or(|ts| cursor.is_none_or(|k| ts > k));
    let mut sentinel_seq = frames.last().map(|f| f.seq).unwrap_or(snap.cut_seq);
    if emit_terminal {
        if let Some(terminal_seq) = snap.terminal_seq {
            sentinel_seq = sentinel_seq.min(terminal_seq.saturating_sub(1));
        }
    }
    frames.push(crate::reattach::WorkflowProgressFrame {
        v: 1,
        seq: sentinel_seq,
        phase: crate::reattach::Phase::Snapshot,
        kind: crate::reattach::FrameKind::SnapshotComplete,
    });
    if emit_terminal {
        let outcome = replay_terminal_outcome(snapshot);
        let output = snap
            .result
            .clone()
            .or(snap.error.clone())
            .unwrap_or_default();
        frames.push(crate::reattach::WorkflowProgressFrame {
            v: 1,
            seq: snap.terminal_seq.unwrap_or(0),
            phase: crate::reattach::Phase::Live,
            kind: crate::reattach::FrameKind::Terminal { outcome, output },
        });
    }

    // Convert Vec<WorkflowProgressFrame> into an SSE stream and return.
    let sse_stream = futures::stream::iter(
        frames
            .into_iter()
            .map(|f| Ok::<_, std::convert::Infallible>(workflow_frame_sse(&f))),
    );
    Sse::new(sse_stream).into_response()
}

struct FoldedProgressSnapshot {
    snap: bridge_core::task_store::TaskProgressSnapshot,
    events: Vec<bridge_core::orch::OrchEvent>,
    locator: Option<bridge_core::task_store::TaskAttemptLocator>,
    workflow_outcome: Option<bridge_core::execution_policy::WorkflowDurableOutcomeV1>,
}

async fn fold_or_typed_snapshot(
    store: &Arc<dyn bridge_core::task_store::TaskStore>,
    task: &TaskId,
) -> Result<FoldedProgressSnapshot, BridgeError> {
    let locator = store.get_attempt_locator(task).await?;
    let fi = store.journal_fold_inputs(task).await?;
    let is_terminal = matches!(
        fi.scalars.status,
        bridge_core::task_store::TaskRecordStatus::Completed
            | bridge_core::task_store::TaskRecordStatus::Failed
            | bridge_core::task_store::TaskRecordStatus::Canceled
            | bridge_core::task_store::TaskRecordStatus::Interrupted
    );
    let eligible = fi.complete_from_birth && (!is_terminal || fi.scalars.terminal_seq.is_some());
    if eligible {
        // ONE consistent read (journal_fold_inputs): `events` and `snap.cut_seq` agree by construction.
        let snap = bridge_core::task_store::fold_journal_to_snapshot(&fi.events, &fi.scalars)?;
        let workflow_outcome = store.workflow_task_evidence(task).await?.workflow_outcome;
        Ok(FoldedProgressSnapshot {
            snap,
            events: fi.events,
            locator,
            workflow_outcome,
        })
    } else {
        // Ineligible (legacy / cancel_if_working- or sweep-terminated): the typed snapshot is a SECOND
        // store read, so `fi.events` (from the first read) may not cover up to `snap.cut_seq`. Re-read the
        // journal and BOUND `events` to `snap.cut_seq` — otherwise a rich row committed between the two
        // reads (seq in (fi.cut_seq, snap.cut_seq]) is absent from the snapshot yet dedup'd out of the live
        // tail (working_sse `dedup_floor`), dropping it entirely. Bounding keeps `events` ⟂ `cut_seq`
        // consistent: anything above `cut` is delivered live.
        let snap = store.progress_snapshot(task).await?;
        let cut = snap.cut_seq;
        let events = store
            .journal_from(task, -1)
            .await?
            .into_iter()
            .filter(|e| e.seq <= cut)
            .collect();
        let workflow_outcome = store.workflow_task_evidence(task).await?.workflow_outcome;
        Ok(FoldedProgressSnapshot {
            snap,
            events,
            locator,
            workflow_outcome,
        })
    }
}

fn replay_terminal_outcome(snapshot: &FoldedProgressSnapshot) -> crate::reattach::TerminalOutcome {
    use bridge_core::execution_policy::WorkflowDurableOutcomeV1;
    use bridge_core::task_store::TaskRecordStatus;

    match snapshot.workflow_outcome {
        Some(WorkflowDurableOutcomeV1::Completed) => crate::reattach::TerminalOutcome::Completed,
        Some(WorkflowDurableOutcomeV1::CompletedDegraded) => {
            crate::reattach::TerminalOutcome::CompletedDegraded
        }
        Some(WorkflowDurableOutcomeV1::Canceled) => crate::reattach::TerminalOutcome::Canceled,
        Some(WorkflowDurableOutcomeV1::Failed | WorkflowDurableOutcomeV1::Interrupted) => {
            crate::reattach::TerminalOutcome::Failed
        }
        None => match snapshot.snap.status {
            TaskRecordStatus::Completed => crate::reattach::TerminalOutcome::Completed,
            TaskRecordStatus::Canceled => crate::reattach::TerminalOutcome::Canceled,
            TaskRecordStatus::Failed
            | TaskRecordStatus::Interrupted
            | TaskRecordStatus::Working => crate::reattach::TerminalOutcome::Failed,
        },
    }
}

/// Build the streaming working SSE response: subscribe to the task's live progress
/// hub FIRST (the exactly-once boundary), replay the durable snapshot, emit
/// `SnapshotComplete`, then live-tail the broadcast receiver until the `Terminal`
/// frame, then close.
///
/// Exactly-once across the snapshot↔live boundary: `rx = hub.subscribe()` happens
/// BEFORE the snapshot read, so a frame published between the snapshot cut and the
/// live tail is buffered in `rx` (no gap), and the dedup floor drops any live frame
/// whose seq is already covered by the snapshot (no dup).
///
/// Races handled:
/// - No hub registered yet (runner not started / just deregistered) → re-`get`; if
///   now terminal, replay via [`terminal_sse_response`]; else a RETRYABLE JSON-RPC
///   error (the client retries — the durable snapshot makes this lossless).
/// - I5 terminal-during-snapshot: the post-subscribe snapshot reads a terminal
///   status → replay via [`terminal_sse_response`] (do NOT rely on `rx` Closed).
/// - I7 broadcast lag: `RecvError::Lagged` → emit ONE retryable `event: error` SSE
///   event then close (the client reconnects with its `Last-Event-ID` cursor and
///   re-snapshots — no lost state because the snapshot is durable).
async fn working_sse_response(
    srv: &Arc<InboundServer>,
    task_id: &TaskId,
    cursor: Option<i64>,
    id: Value,
) -> Response {
    // Look up the per-task progress hub.
    let hub = srv.progress_hubs().lock().await.get(task_id).cloned();
    let hub = match hub {
        Some(h) => h,
        None => {
            // No hub: the runner hasn't registered yet, or it just deregistered on
            // finishing. Re-`get` to disambiguate: if the task is now terminal, the
            // runner finished — replay the terminal snapshot. Otherwise it is a
            // transient bind/dereg window → a RETRYABLE error (the client retries;
            // the durable snapshot makes the retry lossless).
            return match srv.task_store().get(task_id).await {
                Ok(Some(rec)) if rec.status.is_terminal() => {
                    match fold_or_typed_snapshot(srv.task_store(), task_id).await {
                        Ok(snapshot) => terminal_sse_response(&snapshot, cursor),
                        Err(_) => bridge_err_to_jsonrpc(id, &BridgeError::StoreFailure),
                    }
                }
                // Still Working but no hub: a transient bind/dereg window. Map to a
                // server-side (INTERNAL, not 400-reject) error so the client retries
                // rather than treating it as a permanent not-found.
                Ok(Some(_)) => bridge_err_to_jsonrpc(id, &BridgeError::AgentOverloaded),
                Ok(None) => bridge_err_to_jsonrpc(id, &BridgeError::TaskNotFound),
                Err(_) => bridge_err_to_jsonrpc(id, &BridgeError::StoreFailure),
            };
        }
    };

    // EXACTLY-ONCE BOUNDARY: subscribe BEFORE reading the snapshot. A frame
    // published after this point is buffered in `rx`, so nothing is lost in the
    // window between the snapshot cut and the start of the live tail.
    let rx = hub.subscribe();
    let terminal_published_before_snapshot = hub.terminal_published();

    // Read the durable snapshot.
    let snapshot = match fold_or_typed_snapshot(srv.task_store(), task_id).await {
        Ok(s) => s,
        Err(_) => return bridge_err_to_jsonrpc(id, &BridgeError::StoreFailure),
    };
    let snap = &snapshot.snap;

    // A terminal published before this snapshot implies the optional summary
    // barrier and durable marker had already settled, so finite replay is safe.
    // Otherwise the primary row became terminal inside that barrier: retain the
    // subscribe-first receiver and wait for its finalized terminal projection.
    if snap.status.is_terminal() && terminal_published_before_snapshot {
        return terminal_sse_response(&snapshot, cursor);
    }

    // Snapshot phase: cursor-filtered, seq-ordered frames + a SnapshotComplete
    // sentinel (seq = max snapshot frame seq, else cut_seq).
    let mut snapshot_vec = locator_progress_frames(
        snapshot.locator.as_ref(),
        locator_snapshot_seq(&snapshot),
        crate::reattach::Phase::Snapshot,
    );
    snapshot_vec.extend(rich_snapshot_frames(snap, &snapshot.events, cursor));
    let mut sentinel_seq = snapshot_vec.last().map(|f| f.seq).unwrap_or(snap.cut_seq);
    if snap.status.is_terminal() {
        if let Some(terminal_seq) = snap.terminal_seq {
            sentinel_seq = sentinel_seq.min(terminal_seq.saturating_sub(1));
        }
    }
    snapshot_vec.push(crate::reattach::WorkflowProgressFrame {
        v: 1,
        seq: sentinel_seq,
        phase: crate::reattach::Phase::Snapshot,
        kind: crate::reattach::FrameKind::SnapshotComplete,
    });

    // Durable rows at or below the snapshot cut are replay duplicates. The
    // terminal projection is different: its sequence was allocated by the
    // primary write before the optional summary barrier, so it must remain live
    // unless the caller cursor itself already covers it.
    let snapshot_cut = snap.cut_seq;
    let snapshot_telemetry = snapshot
        .locator
        .as_ref()
        .and_then(|locator| locator.telemetry_unavailable);

    // Build the streaming SSE body: the snapshot vec first, then the live tail from
    // `rx`. `async_stream::stream!` lets us write the imperative snapshot-then-tail
    // logic; the receiver is MOVED in so the subscribe already happened at
    // handler-call time (the test publishes AFTER the handler returns).
    let stream = async_stream::stream! {
        // 1. Replay the snapshot phase.
        for f in snapshot_vec {
            yield Ok::<_, std::convert::Infallible>(workflow_frame_sse(&f));
        }
        // 2. Live-tail the hub until the Terminal frame.
        let mut rx = rx;
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let is_terminal = matches!(
                        &frame.kind,
                        crate::reattach::FrameKind::Terminal { .. }
                    );
                    let is_telemetry = matches!(
                        &frame.kind,
                        crate::reattach::FrameKind::TelemetryUnavailable { .. }
                    );
                    let telemetry_replayed = matches!(
                        &frame.kind,
                        crate::reattach::FrameKind::TelemetryUnavailable { reason }
                            if Some(*reason) == snapshot_telemetry
                    );
                    if cursor.is_some_and(|seen| frame.seq <= seen) {
                        if is_terminal {
                            break;
                        }
                        continue;
                    }
                    if telemetry_replayed
                        || (frame.seq <= snapshot_cut && !is_terminal && !is_telemetry)
                    {
                        continue;
                    }
                    yield Ok(workflow_frame_sse(&frame));
                    // END the stream after emitting a Terminal-kind frame.
                    if is_terminal {
                        break;
                    }
                }
                // I7: the receiver lagged (the runner outran this slow consumer) →
                // emit ONE retryable error event then close. The client reconnects
                // with its Last-Event-ID cursor and re-snapshots — lossless because
                // the snapshot is durable.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    yield Ok(
                        SseEvent::default()
                            .event("error")
                            .data(
                                serde_json::json!({"retryable": true, "reason": "lagged"})
                                    .to_string(),
                            ),
                    );
                    break;
                }
                // The hub was dropped (the task finalized and removed the hub) →
                // close. The durable terminal is still readable via a fresh subscribe.
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    // The working stream is long-lived (the in-flight tail) → keep-alive is
    // appropriate here, unlike the FINITE terminal branch.
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Build the ordered, cursor-filtered `Vec<WorkflowProgressFrame>` for the snapshot phase.
///
/// `cursor`: `None` passes everything including seq 0; `Some(K)` passes only `seq > K`.
/// Frames from `snap.checkpoints` become `NodeFinished` entries; frames from
/// `snap.starts` become `NodeStarted` entries. The result is sorted ascending by seq.
fn snapshot_frames(
    snap: &bridge_core::task_store::TaskProgressSnapshot,
    cursor: Option<i64>,
) -> Vec<crate::reattach::WorkflowProgressFrame> {
    // `pass(seq)` returns true if the frame should be included given the cursor.
    // Absent cursor → include everything (including seq 0). Some(K) → only seq > K.
    let pass = |seq: i64| cursor.is_none_or(|k| seq > k);

    let mut frames = Vec::new();

    // Finished nodes (checkpoints): tuple = (node, output, ok, seq).
    for (node, output, ok, seq) in &snap.checkpoints {
        if pass(*seq) {
            frames.push(crate::reattach::WorkflowProgressFrame {
                v: 1,
                seq: *seq,
                phase: crate::reattach::Phase::Snapshot,
                kind: crate::reattach::FrameKind::NodeFinished {
                    node: node.as_str().to_string(),
                    ok: *ok,
                    output: output.clone(),
                    usage: None,
                    terminal_json: None,
                    policy_trigger_json: None,
                },
            });
        }
    }

    // In-progress nodes (starts): tuple = (node, seq).
    for (node, seq) in &snap.starts {
        if pass(*seq) {
            frames.push(crate::reattach::WorkflowProgressFrame {
                v: 1,
                seq: *seq,
                phase: crate::reattach::Phase::Snapshot,
                kind: crate::reattach::FrameKind::NodeStarted {
                    node: node.as_str().to_string(),
                    selection: None,
                },
            });
        }
    }

    // Sort ascending by seq so the client sees events in the order they occurred.
    frames.sort_by_key(|f| f.seq);
    frames
}

#[derive(Clone)]
struct ToolCallBase {
    tool_call_id: String,
    title: String,
    kind: String,
    status: String,
    locations: Vec<String>,
    content: Option<bridge_core::orch::ContentSummary>,
}

#[derive(Clone, Default)]
struct ToolCallPatch {
    tool_call_id: String,
    title: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    locations: Option<Vec<String>>,
    content: Option<bridge_core::orch::ContentSummary>,
}

#[derive(Default)]
struct ToolCallFold {
    base: Option<ToolCallBase>,
    patch: ToolCallPatch,
    last_seq: i64,
}

/// Build the ordered, cursor-filtered snapshot phase including folded rich ACP rows.
///
/// Node frames retain journaled configuration intent, including starts of completed nodes.
/// Rich rows are folded
/// over the durable journal in seq order, merged with node frames, and only then
/// filtered by the cursor so the reattach snapshot has one consistent ordering.
fn rich_snapshot_frames(
    snap: &bridge_core::task_store::TaskProgressSnapshot,
    events: &[bridge_core::orch::OrchEvent],
    cursor: Option<i64>,
) -> Vec<crate::reattach::WorkflowProgressFrame> {
    let mut frames = snapshot_frames(snap, None);
    let node_frame_positions = frames
        .iter()
        .enumerate()
        .filter_map(|(index, frame)| match &frame.kind {
            crate::reattach::FrameKind::NodeFinished { node, .. } => {
                Some((frame.seq, node.clone(), index))
            }
            _ => None,
        })
        .map(|(seq, node, index)| ((seq, node), index))
        .collect::<std::collections::HashMap<_, _>>();
    let mut latest_plan = None;
    let mut latest_starts = std::collections::HashMap::new();
    let mut tool_calls = std::collections::HashMap::<String, ToolCallFold>::new();

    for event in events {
        match &event.kind {
            bridge_core::orch::OrchEventKind::NodeStarted { node, .. } => {
                latest_starts.insert(node, event);
            }
            bridge_core::orch::OrchEventKind::NodeFinished { node, .. } => {
                if let Some(index) = node_frame_positions.get(&(event.seq, node.clone())) {
                    if let Some(projected) = crate::reattach::project_orch_frame(
                        &event.kind,
                        crate::reattach::Phase::Snapshot,
                        event.seq,
                    ) {
                        frames[*index] = projected;
                    }
                }
            }
            bridge_core::orch::OrchEventKind::Plan { .. } => {
                latest_plan = crate::reattach::project_orch_frame(
                    &event.kind,
                    crate::reattach::Phase::Snapshot,
                    event.seq,
                );
            }
            bridge_core::orch::OrchEventKind::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                locations,
                content,
            } => {
                let entry = tool_calls.entry(tool_call_id.clone()).or_default();
                entry.base = Some(ToolCallBase {
                    tool_call_id: tool_call_id.clone(),
                    title: title.clone(),
                    kind: kind.clone(),
                    status: status.clone(),
                    locations: locations.clone(),
                    content: content.clone(),
                });
                entry.patch = ToolCallPatch::default();
                entry.last_seq = event.seq;
            }
            bridge_core::orch::OrchEventKind::ToolCallUpdate {
                tool_call_id,
                title,
                kind,
                status,
                locations,
                content,
            } => {
                let entry = tool_calls.entry(tool_call_id.clone()).or_default();
                if let Some(base) = entry.base.as_mut() {
                    if let Some(title) = title {
                        base.title = title.clone();
                    }
                    if let Some(kind) = kind {
                        base.kind = kind.clone();
                    }
                    if let Some(status) = status {
                        base.status = status.clone();
                    }
                    if let Some(locations) = locations {
                        base.locations = locations.clone();
                    }
                    if let Some(content) = content {
                        base.content = Some(content.clone());
                    }
                } else {
                    entry.patch.tool_call_id = tool_call_id.clone();
                    if let Some(title) = title {
                        entry.patch.title = Some(title.clone());
                    }
                    if let Some(kind) = kind {
                        entry.patch.kind = Some(kind.clone());
                    }
                    if let Some(status) = status {
                        entry.patch.status = Some(status.clone());
                    }
                    if let Some(locations) = locations {
                        entry.patch.locations = Some(locations.clone());
                    }
                    if let Some(content) = content {
                        entry.patch.content = Some(content.clone());
                    }
                }
                entry.last_seq = event.seq;
            }
            _ => {}
        }
    }

    for (node, event) in latest_starts {
        let projected = crate::reattach::project_orch_frame(
            &event.kind,
            crate::reattach::Phase::Snapshot,
            event.seq,
        )
        .expect("node starts project");
        if let Some(frame) = frames.iter_mut().find(|frame| matches!(&frame.kind, crate::reattach::FrameKind::NodeStarted { node: started, .. } if started == node)) {
            if frame.seq == event.seq { *frame = projected; }
        } else if matches!(&event.kind, bridge_core::orch::OrchEventKind::NodeStarted { selection: Some(_), .. }) {
            // Completed/terminal nodes no longer have a typed start row. Preserve its
            // journal sequence so the normal ordering and cursor filter still apply.
            frames.push(projected);
        }
    }

    if let Some(frame) = latest_plan {
        frames.push(frame);
    }

    frames.extend(tool_calls.into_values().filter_map(|tool| {
        let kind = if let Some(base) = tool.base {
            bridge_core::orch::OrchEventKind::ToolCall {
                tool_call_id: base.tool_call_id,
                title: base.title,
                kind: base.kind,
                status: base.status,
                locations: base.locations,
                content: base.content,
            }
        } else {
            bridge_core::orch::OrchEventKind::ToolCallUpdate {
                tool_call_id: tool.patch.tool_call_id,
                title: tool.patch.title,
                kind: tool.patch.kind,
                status: tool.patch.status,
                locations: tool.patch.locations,
                content: tool.patch.content,
            }
        };
        crate::reattach::project_orch_frame(&kind, crate::reattach::Phase::Snapshot, tool.last_seq)
    }));

    frames.sort_by_key(|frame| frame.seq);
    frames
        .into_iter()
        .filter(|frame| cursor.is_none_or(|k| frame.seq > k))
        .collect()
}

/// Spawn the local-backend producer for an already-resolved [`LocalDispatch`]: drive
/// the translator on the bound backend and forward each translated event into the
/// mpsc channel. Stops if the receiver is dropped (client disconnect).
///
/// The producer OWNS the dispatch's [`BindingGuard`] (when present — a first message;
/// a follow-up reuses the binding and carries no guard). The guard is moved into the
/// spawned task and dropped on EVERY exit — clean terminal flush, translator-emitted
/// terminal, OR early `return` on receiver-gone — so the binding/lease/stash are
/// evicted on the non-clean disconnect path too, not just on a clean Done/Failed.
fn spawn_local_producer(
    srv: &Arc<InboundServer>,
    routed: RoutedCall,
    dispatch: LocalDispatch,
    diagnostic: Arc<dyn DiagnosticObserver>,
    tx: tokio::sync::mpsc::Sender<Result<Event, BridgeError>>,
    mut history: Option<bridge_coordinator::DirectAttemptHandle>,
    admission: Option<crate::drain::AdmissionGuard>,
) {
    let store = srv.store.clone();
    let policy = srv.policy().clone();
    let observer = srv.coordinator().observer();
    let harvest_audit_store: Arc<dyn bridge_core::harvest::HarvestAuditStore> = Arc::new(
        bridge_core::task_store::TaskStoreHarvestAuditStore::new(srv.task_store().clone()),
    );
    // Only unary `message/send` honours `client_watching`; a streaming turn keeps the
    // unwatched default work cutoff.
    let liveness = served_turn_liveness(&routed, false);
    let coordinator = srv.coordinator().clone();
    let eligible = dispatch.seed.is_none() && dispatch.injects.is_empty();
    let task = routed.task;
    let session = dispatch.session.clone();
    let mut parts = served_parts(
        routed.handoff_from.is_some(),
        dispatch.seed.as_deref(),
        &dispatch.injects,
        routed.parts,
    );
    let backend = dispatch.backend;
    let turn_meta = dispatch.turn_meta;
    let prefix_capability = backend.prefix_attestation_capability();
    let prefix_attestation_request = turn_meta
        .as_ref()
        .map(|meta| meta.prefix_attestation_request.clone())
        .unwrap_or_default();
    append_attestation_contract_to_last_part(
        &mut parts,
        &prefix_capability,
        &prefix_attestation_request,
    );
    // Moved into the task: its Drop evicts the binding/lease/stash on ANY exit.
    let guard = dispatch.guard;
    let lease = dispatch.lease;
    let warm = dispatch.warm_guard;
    let obs_ctx = dispatch.obs_ctx.clone();
    // cancel-tokens F2: the per-turn abort token (a force-reset cancels it).
    let abort = dispatch.abort;

    tokio::spawn(async move {
        let _admission = admission;
        // Hold the guard for the whole producer; dropped on every return path below.
        let _guard = guard;
        // Keep the bound backend leased for this turn even if another producer evicts the binding.
        let _lease = lease;
        let mut warm = warm;
        let started = std::time::Instant::now();
        let mut ttft = None;
        let mut last_usage: Option<bridge_core::orch::UsageSnapshot> = None;
        observer.record(&bridge_core::ports::ObsEvent::TurnStarted { ctx: &obs_ctx });

        let turn_meta = turn_meta.map(|m| TurnMeta {
            liveness: liveness.clone(),
            ..m
        });
        let retained = if eligible {
            coordinator
                .retained_prompt(turn_meta.as_ref(), history.as_ref(), &backend, &abort)
                .await
        } else {
            None
        };
        let switching = retained.is_some();
        let evidence_setup = if switching {
            history
                .as_ref()
                .zip(turn_meta.as_ref())
                .map_or(Ok(()), |(h, m)| {
                    h.prepare_terminal_evidence(m.generation, &session, &m.turn_id)
                })
        } else {
            Ok(())
        };
        let history_log = coordinator
            .session_manager
            .transcript(routed.auth.caller_id(), turn_meta.as_ref())
            .await;
        stage_served_turn(backend.as_ref(), &session, turn_meta, liveness).await;
        let weak_tx = tx.downgrade();
        let disconnect = bridge_core::translator::DisconnectDrainSignal::with_closed_check(
            Arc::new(move || weak_tx.upgrade().is_none_or(|sender| sender.is_closed())),
        );
        let translator = match dispatch.usage {
            Some(usage) => Translator::for_turn(backend.clone(), Some(usage)),
            None => Translator::new(), // Explicit compatibility path without installed accounting.
        }
        .with_retained_prompt(retained)
        .with_transcript(history_log)
        .with_disconnect_signal(Some(disconnect.clone()));
        if let Some(history) = history.as_mut() {
            let dispatch = match evidence_setup {
                Ok(()) => history.mark_prompt_dispatch().await,
                Err(error) => Err(error),
            };
            if let Err(error) = dispatch {
                let failure = translator.reject_preparation(error.into()).await;
                let _ = history
                    .finish("failed", "dispatch_barrier_failed", true, "not_needed")
                    .await;
                let _ = tx.send(Err(failure.surfaced_error())).await;
                let _ = tx.send(Ok(Event::terminal(TaskOutcome::Failed))).await;
                return;
            }
        }
        if tx.is_closed() && history.is_some() {
            if let Some(history) = history.as_mut() {
                let _ = history
                    .finish("canceled", "disconnected", false, "not_needed")
                    .await;
            }
            return;
        }
        let mut events = translator.run_observed_with_attempt_telemetry(
            backend.as_ref(),
            store.as_ref(),
            policy.as_ref(),
            &task,
            &session,
            parts,
            diagnostic,
            obs_ctx.clone(),
            harvest_audit_store.clone(),
            history.as_ref().map_or_else(
                || {
                    Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder)
                        as Arc<dyn bridge_core::attempt_activity::AttemptRecorder>
                },
                |h| h.activity_recorder(),
            ),
            history.as_ref().map_or_else(
                || {
                    Arc::new(bridge_core::terminal_evidence::SharedTurnEvidence::unsupported())
                        as Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink>
                },
                |h| h.terminal_evidence_sink(),
            ),
        );
        let mut stream_cleanup = "unknown";
        let mut errored = false;
        let mut budget_refused = false;
        // Whether the translator already emitted its own terminal frame (a
        // user-cancelled turn ends with Update::Done{stop_reason:"cancelled"},
        // which the translator maps to a terminal Canceled event). If so we must
        // NOT append a second terminal — we honor the one it sent.
        let mut translator_terminal = false;
        let mut disconnected = false;
        loop {
            // Race the next translator event against caller-disconnect. The
            // `tx.closed()` arm is essential for an IDLE backend stream: a producer
            // parked in `events.next()` (a still-running turn) would otherwise never
            // observe the dropped receiver, and its `_guard` Drop (lease/stash
            // eviction) would never fire. On disconnect we return early → guard drops.
            let ev = tokio::select! {
                biased;
                // cancel-tokens F2 (L1 — abort arm FIRST, biased): a force-reset cancelled this turn.
                // Emit a terminal Canceled and STOP without polling events — a pre-first-poll abort means
                // `backend.prompt` never runs, so the released (cleared) session is never re-minted.
                _ = abort.cancelled() => {
                    if let Some(warm) = warm.as_mut() {
                        warm.observe_exit(WarmCompletionExit::Canceled);
                    }
                    if !translator_terminal {
                        let _ = tx.send(Ok(Event::terminal(TaskOutcome::Canceled))).await;
                    }
                    let outcome = bridge_core::ports::TurnOutcome::Canceled;
                    observer.record(&bridge_core::ports::ObsEvent::TurnFinished {
                        ctx: &obs_ctx,
                        latency: started.elapsed(),
                        ttft,
                        outcome: &outcome,
                    });
                    observer.record(&bridge_core::ports::ObsEvent::UsageFinalized {
                        ctx: &obs_ctx,
                        usage: last_usage.as_ref(),
                        fin: bridge_core::ports::UsageFinalization::TurnFinal,
                    });
                    if let Some(warm) = warm.take() {
                        let _ = warm.complete().await;
                    }
                    return;
                }
                // Once prompt ownership exists, a queued backend result wins
                // over a simultaneous receiver close. That makes an already-
                // observed structured failure arm expiry before disconnect
                // cleanup; a merely pending backend still loses immediately to
                // `tx.closed()`. The force-reset abort remains first because it
                // must never poll a session that has already been released.
                maybe = events.next() => match maybe {
                    Some(ev) => ev,
                    None => {
                        if disconnect.stopped_on_pending() {
                            disconnected = true;
                        }
                        break;
                    }
                },
                _ = tx.closed() => {
                    disconnected = true;
                    break;
                }
            };
            // Slice 2: usage is telemetry — record it on the warm handle, never forward to SSE.
            if let Ok(e) = &ev {
                if e.kind() == &EventKind::Usage {
                    if let Some(snap) = e.usage_snapshot() {
                        last_usage = Some(snap.clone());
                        if let Some(w) = warm.as_ref() {
                            w.record_usage(snap.clone()).await;
                        }
                    }
                    if tx.is_closed() {
                        disconnected = true;
                        break;
                    }
                    continue;
                }
            }
            if ttft.is_none() {
                ttft = Some(started.elapsed());
            }
            // Track whether the stream ended with an error.
            if let Err(error) = &ev {
                stream_cleanup = error.cleanup.as_str();
                budget_refused |= matches!(error.original, BridgeError::BudgetRefused { .. });
                if let Some(warm) = warm.as_mut() {
                    // Arm expiry before the channel send below can await or be
                    // canceled by a disconnected receiver.
                    warm.observe_exit(WarmCompletionExit::Error(&error.original));
                }
                errored = true;
            }
            // Note a translator-emitted terminal (e.g. Canceled) so we don't
            // overwrite it with our default clean-end Completed below.
            if let Ok(e) = &ev {
                if e.kind() == &EventKind::Terminal {
                    translator_terminal = true;
                    if e.outcome() == Some(TaskOutcome::Canceled) {
                        if let Some(warm) = warm.as_mut() {
                            warm.observe_exit(WarmCompletionExit::Canceled);
                        }
                    }
                }
            }
            // If the receiver is gone (client disconnected) stop driving. The
            // `_guard` Drop still evicts the binding/lease/stash on this early return.
            if tx
                .send(ev.map_err(|failure| failure.surfaced_error()))
                .await
                .is_err()
            {
                disconnected = true;
                break;
            }
        }
        if disconnected {
            disconnect.mark_disconnected();
            // Failure observation is independent of SSE delivery on both uncapped and
            // governed paths: once prompt ownership exists and the receiver closes, drain
            // buffered ready provider updates (bounded at the raw provider-update layer by
            // `DisconnectDrainSignal` while letting local SQLite usage writes finish) so a
            // queued fatal error still marks the turn failed and expires the exact warm
            // session, while a pending provider stops immediately and runaway ready bursts
            // stay bounded.
            if !switching
                && !abort.is_cancelled()
                && !errored
                && disconnect.is_prompt_opened()
                && !disconnect.stopped_on_pending()
            {
                loop {
                    let next = tokio::select! {
                        biased;
                        _ = abort.cancelled() => break,
                        maybe = events.next() => maybe,
                    };
                    match next {
                        Some(Err(failure)) => {
                            errored = true;
                            stream_cleanup = failure.cleanup.as_str();
                            if let Some(warm) = warm.as_mut() {
                                warm.observe_exit(WarmCompletionExit::Error(&failure.original));
                            }
                            break;
                        }
                        Some(Ok(e)) => {
                            if e.kind() == &EventKind::Usage {
                                if let Some(snap) = e.usage_snapshot() {
                                    last_usage = Some(snap.clone());
                                    if let Some(w) = warm.as_ref() {
                                        w.record_usage(snap.clone()).await;
                                    }
                                }
                            }
                        }
                        None => break,
                    }
                }
            }
            if !errored {
                if let Some(warm) = warm.as_mut() {
                    warm.observe_exit(WarmCompletionExit::Canceled);
                }
            }
            // Receiver gone — emit exactly one TurnFinished(Canceled), settle
            // warm cleanup, then return. This path also handles usage events,
            // which are intentionally not forwarded through the channel.
            observer.record(&bridge_core::ports::ObsEvent::TurnFinished {
                ctx: &obs_ctx,
                latency: started.elapsed(),
                ttft,
                outcome: &if errored {
                    bridge_core::ports::TurnOutcome::Failed(bridge_core::ports::FailureClass::Other)
                } else {
                    bridge_core::ports::TurnOutcome::Canceled
                },
            });
            observer.record(&bridge_core::ports::ObsEvent::UsageFinalized {
                ctx: &obs_ctx,
                usage: last_usage.as_ref(),
                fin: bridge_core::ports::UsageFinalization::TurnFinal,
            });
            if let Some(warm) = warm.take() {
                stream_cleanup = match warm.complete().await {
                    Ok(disposition) => disposition.as_str(),
                    Err(_) => "failed",
                };
            }
            if let Some(history) = history.as_mut() {
                let _ = history
                    .finish(
                        if errored { "failed" } else { "canceled" },
                        "disconnected",
                        errored,
                        stream_cleanup,
                    )
                    .await;
            }
            return;
        }
        if history.is_some() {
            if !errored && !translator_terminal {
                if let Some(warm) = warm.as_mut() {
                    warm.observe_exit(WarmCompletionExit::Normal);
                }
            }
            if let Some(warm) = warm.take() {
                stream_cleanup = match warm.complete().await {
                    Ok(disposition) => disposition.as_str(),
                    Err(_) => "failed",
                };
            }
        }
        if let Some(history) = history.as_mut() {
            let outcome = if errored {
                "failed"
            } else if translator_terminal {
                "canceled"
            } else {
                "completed"
            };
            if let Err(error) = history
                .finish(outcome, "stream_finished", errored, stream_cleanup)
                .await
            {
                errored = true;
                if !budget_refused {
                    let _ = tx.send(Err(error)).await;
                }
            }
        }
        // Append exactly one terminal frame after the inner stream ends, UNLESS
        // the translator already sent its own terminal (cancelled turn).
        // A clean stream end -> Completed; an errored stream -> Failed.
        if !translator_terminal {
            let outcome = if errored {
                TaskOutcome::Failed
            } else {
                TaskOutcome::Completed
            };
            let _ = tx.send(Ok(Event::terminal(outcome))).await;
        }
        let outcome = if translator_terminal {
            bridge_core::ports::TurnOutcome::Canceled
        } else if errored {
            bridge_core::ports::TurnOutcome::Failed(bridge_core::ports::FailureClass::Other)
        } else {
            bridge_core::ports::TurnOutcome::Success
        };
        observer.record(&bridge_core::ports::ObsEvent::TurnFinished {
            ctx: &obs_ctx,
            latency: started.elapsed(),
            ttft,
            outcome: &outcome,
        });
        observer.record(&bridge_core::ports::ObsEvent::UsageFinalized {
            ctx: &obs_ctx,
            usage: last_usage.as_ref(),
            fin: bridge_core::ports::UsageFinalization::TurnFinal,
        });
        if !errored && !translator_terminal {
            if let Some(warm) = warm.as_mut() {
                warm.observe_exit(WarmCompletionExit::Normal);
            }
        }
        if let Some(warm) = warm.take() {
            let _ = warm.complete().await;
        }
        // `_guard` drops here too (clean exit) → eviction. Channel closes on drop ->
        // SSE stream terminates after the terminal flush.
    });
}

/// Spawn the delegate producer: open the delegation, persist `local->peer` as
/// soon as the peer id is known, feed peer events into the same mpsc->SSE path,
/// and run the CONSOLIDATED cancel supervisor (`select!` over the next peer
/// event, `tx.closed()` for caller-disconnect — works even if the peer stream is
/// IDLE — and an inbound `CancelTask` having latched `cancel_requested`).
fn spawn_delegate_producer(
    srv: &Arc<InboundServer>,
    routed: RoutedCall,
    tx: tokio::sync::mpsc::Sender<Result<Event, BridgeError>>,
    admission: Option<crate::drain::AdmissionGuard>,
) {
    let delegation = srv.delegation.clone();
    let store = srv.store.clone();
    let guard = srv.cancelled_peers.clone();
    let local = routed.task;
    let parts = routed.parts;
    let auth = routed.auth;

    tokio::spawn(async move {
        let _admission = admission;
        // 1. Open the delegation. On failure, surface a terminal error frame.
        let delegated = match delegation.delegate(&auth, &local, parts).await {
            Ok(d) => d,
            Err(e) => {
                let _ = tx.send(Err(e)).await;
                // Delegation-open failure: no terminal frame — the error frame is terminal.
                return;
            }
        };
        let mut events = delegated.events;
        let mut peer_watch = delegated.peer_task;

        // 2. Background watcher: persist local->peer once the id appears, and
        //    honor the early-cancel latch (case c) the instant the id is known.
        spawn_peer_persist(
            store.clone(),
            delegation.clone(),
            guard.clone(),
            local.clone(),
            peer_watch.clone(),
        );

        // 3. Consolidated event/cancel loop.
        loop {
            tokio::select! {
                // (i) next peer event -> forward to SSE.
                maybe = events.next() => {
                    match maybe {
                        Some(ev) => {
                            if tx.send(ev).await.is_err() {
                                // Receiver gone mid-send: treat as disconnect.
                                cancel_peer_now(&delegation, &store, &guard, &local, &mut peer_watch).await;
                                // Client disconnected — no terminal frame needed.
                                return;
                            }
                        }
                        None => {
                            // Peer stream terminated normally — append terminal Completed frame.
                            let _ = tx.send(Ok(Event::terminal(TaskOutcome::Completed))).await;
                            return;
                        }
                    }
                }
                // (ii) caller disconnected (works even if the peer stream is IDLE).
                _ = tx.closed() => {
                    cancel_peer_now(&delegation, &store, &guard, &local, &mut peer_watch).await;
                    // Client disconnected — no terminal frame (receiver is gone).
                    return;
                }
                // (iii) an inbound CancelTask latched cancel_requested.
                _ = poll_cancel_requested(store.as_ref(), &local) => {
                    cancel_peer_now(&delegation, &store, &guard, &local, &mut peer_watch).await;
                    // Canceled by inbound request — append terminal Canceled frame.
                    let _ = tx.send(Ok(Event::terminal(TaskOutcome::Canceled))).await;
                    return;
                }
            }
        }
    });
}

/// Watch the delegation's peer-task channel; when it becomes `Some(peer)`,
/// persist `local->peer`. If a cancel was already requested (early-cancel latch),
/// cancel the peer immediately (case c).
fn spawn_peer_persist(
    store: Arc<dyn SessionStore>,
    delegation: Arc<dyn DelegationPort>,
    guard: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    local: TaskId,
    mut peer_watch: tokio::sync::watch::Receiver<Option<PeerTaskId>>,
) {
    tokio::spawn(async move {
        loop {
            // Clone the value out and drop the (non-Send) watch ref before awaiting.
            let current = peer_watch.borrow_and_update().clone();
            if let Some(peer) = current {
                let _ = store.set_peer_task(&local, &peer).await;
                if store.cancel_requested(&local).await.unwrap_or(false)
                    && try_win_peer_cancel(&guard, &local).await
                {
                    let _ = delegation.cancel(&peer).await;
                }
                return;
            }
            // Wait for the next change; if the sender is dropped, give up.
            if peer_watch.changed().await.is_err() {
                return;
            }
        }
    });
}

/// Resolve the peer id (from the watch; if still `None`, briefly await the next
/// change so a just-assigned id is honored) and cancel the peer. The store's
/// `request_cancel` latch is also set so a not-yet-known id is covered when it
/// later appears via `spawn_peer_persist`.
async fn cancel_peer_now(
    delegation: &Arc<dyn DelegationPort>,
    store: &Arc<dyn SessionStore>,
    guard: &Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    local: &TaskId,
    peer_watch: &mut tokio::sync::watch::Receiver<Option<PeerTaskId>>,
) {
    // Latch first so the race (id appears later) is covered by spawn_peer_persist.
    let _ = store.request_cancel(local).await;

    // Clone the value out and drop the (non-Send) watch ref before awaiting.
    let current = peer_watch.borrow().clone();
    if let Some(peer) = current {
        // Single-cancel guard: only POST if we win the race against cancel_task().
        if try_win_peer_cancel(guard, local).await {
            let _ = delegation.cancel(&peer).await;
        }
        return;
    }
    // Peer id not yet known: wait briefly for it to appear, else rely on the latch.
    if peer_watch.changed().await.is_ok() {
        let next = peer_watch.borrow().clone();
        if let Some(peer) = next {
            if try_win_peer_cancel(guard, local).await {
                let _ = delegation.cancel(&peer).await;
            }
        }
    }
}

/// Resolve only once `cancel_requested(local)` is true. Polls the store on a
/// short interval so an inbound `CancelTask` (which latches the flag) wakes the
/// supervisor's `select!`.
async fn poll_cancel_requested(store: &dyn SessionStore, local: &TaskId) {
    loop {
        if store.cancel_requested(local).await.unwrap_or(false) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Build a `Source` for the local Kiro backend by running the Translator inside an
/// `async_stream::stream!` that owns all the `Arc` clones it needs — no lifetime fight.
/// `liveness` is staged for the leg's turn when the stream is first polled, immediately
/// before translation, as the single-source paths stage theirs (`stage_served_turn`).
#[allow(clippy::too_many_arguments)]
fn local_kiro_source(
    label: String,
    backend: Arc<dyn AgentBackend>,
    usage: Option<bridge_core::translator::PreparedAccountingTurnV1>,
    store: Arc<dyn SessionStore>,
    policy: Arc<dyn PolicyEngine>,
    task: TaskId,
    session: SessionId,
    parts: Vec<Part>,
    diagnostic: Arc<dyn DiagnosticObserver>,
    turn_id: Option<bridge_core::ids::TurnId>,
    activity: Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
    terminal_evidence: Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink>,
    liveness: TurnLivenessRequestV1,
) -> Source {
    let source_label = label.clone();
    // Build the stream by cloning Arc refs into a `'static + Send` stream.
    let stream: crate::fanout::EventStream = Box::pin(async_stream::stream! {
        let attribution = usage.as_ref().map(|u| u.attribution().clone()).unwrap_or_default();
        let translator = match usage {
            Some(usage) => Translator::for_turn(backend.clone(), Some(usage)),
            None => Translator::new(), // Explicit compatibility path without installed accounting.
        };
        let turn_id = match turn_id {
            Some(turn_id) => turn_id,
            None => match mint_turn_id() {
                Ok(turn_id) => turn_id,
                Err(error) => {
                    yield Err(error);
                    return;
                }
            },
        };
        // A fan-out leg has no `TurnMeta` (`resolve_for_fanout` only configures the session).
        stage_served_turn(backend.as_ref(), &session, None, liveness).await;
        let turn_context = bridge_core::ports::TurnContext {
            turn_id,
            session_id: ContextId::parse(session.as_str()).unwrap_or_else(|_| {
                ContextId::parse("fanout-local").expect("fallback context id is valid")
            }),
            task_id: Some(task.clone()),
            workflow: None,
            node: Some(source_label.clone()),
            attempt: 0,
            agent: attribution.agent,
            model: attribution.effective_model,
            effort: attribution.effective_effort,
            mode: attribution.effective_mode,
            prompt_id: None,
            traceparent: None,
        };
        let mut events = translator.run_observed_with_attempt_telemetry(
            backend.as_ref(),
            store.as_ref(),
            policy.as_ref(),
            &task,
            &session,
            parts,
            diagnostic,
            turn_context,
            Arc::new(bridge_core::harvest::NoopHarvestAuditStore),
            activity,
            terminal_evidence,
        );
        while let Some(ev) = events.next().await {
            // A fan-out SOURCE must never emit a terminal frame — the fan-out
            // coordinator owns the single terminal decision. The translator may now
            // emit a terminal Canceled on a cancelled local Done (used by the
            // local-only producer); swallow it here so it doesn't leak into the
            // merge as a labeled mid-stream terminal.
            if matches!(&ev, Ok(e) if e.kind() == &EventKind::Terminal || e.kind() == &EventKind::Usage) {
                continue;
            }
            yield ev.map_err(|failure| failure.surfaced_error());
        }
    });
    Source::from_stream(label, stream)
}

/// Spawn the fan-out producer: build a Kiro source and a peer source, then run
/// `fanout::run` which merges them and sends the terminal frame.
fn spawn_fanout_producer(
    srv: &Arc<InboundServer>,
    routed: RoutedCall,
    tx: tokio::sync::mpsc::Sender<Result<Event, BridgeError>>,
    owner: bridge_core::ids::AttemptIdentity,
    admission: Option<crate::drain::AdmissionGuard>,
) {
    let srv = srv.clone();
    let store = srv.store.clone();
    let policy = srv.policy().clone();
    let delegation = srv.delegation.clone();
    let guard = srv.cancelled_peers.clone();
    let local_source_label = srv.local_source_label.clone();
    let agent_id = local_agent_id(&srv, &routed.target);
    // Like every streaming turn, the local leg ignores `client_watching`.
    let liveness = served_turn_liveness(&routed, false);
    let task = routed.task;
    let session = routed.session;
    let parts = routed.parts.clone();
    let auth = routed.auth;
    let overrides = routed.overrides;
    let session_cwd = routed.session_cwd;

    tokio::spawn(async move {
        let _admission = admission;
        // Mark this task as a fan-out task so Task 6 (cancel_task) can distinguish
        // it from a plain delegate (which also has a peer id in the store).
        let _ = store.set_fanout(&task).await;

        // 1. Resolve the local agent ONCE and HOLD its (backend, lease) for the
        //    source's lifetime: the SAME instance drives the prompt AND is used for
        //    the cancel, so a cmd-change reload mid-fan-out can't swap the backend
        //    out from under either path. `_lease` is kept alive until the producer
        //    task exits. A resolve/configure failure makes the local source a single
        //    labeled error frame (the coordinator's terminal still covers completion).
        let diagnostic = direct_diagnostic_observer();
        let (kiro_source, kiro_backend, _lease): (Source, Option<Arc<dyn AgentBackend>>, _) =
            match resolve_for_fanout(
                &srv,
                &agent_id,
                owner,
                &session,
                overrides.as_ref(),
                session_cwd,
                diagnostic.clone(),
            )
            .await
            {
                Ok((backend, lease, usage)) => {
                    // The streaming fan-out has no durable direct terminal, so
                    // its local leg keeps inert attempt telemetry.
                    let src = local_kiro_source(
                        local_source_label,
                        backend.clone(),
                        usage,
                        store.clone(),
                        policy,
                        task.clone(),
                        session.clone(),
                        parts.clone(),
                        diagnostic,
                        None,
                        Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder),
                        Arc::new(bridge_core::terminal_evidence::SharedTurnEvidence::unsupported()),
                        liveness,
                    );
                    (src, Some(backend), Some(lease))
                }
                Err(e) => (
                    Source::failed(&local_source_label, e.surfaced_error()),
                    None,
                    None,
                ),
            };

        // 2. Build the peer source by opening delegation, keeping its peer-task
        //    watch for the supervisor's latched peer cancel.
        let (peer_source, peer_watch) = match delegation.delegate(&auth, &task, parts).await {
            Ok(d) => {
                // Keep the peer-task watch for the supervisor's latched peer cancel.
                let watch = d.peer_task.clone();
                let src = Source::from_stream("peer", d.events);
                (src, watch)
            }
            Err(e) => {
                // Delegation startup failed: emit one labeled error frame for the peer,
                // then the coordinator's terminal frame covers completion.
                let (_, dummy_rx) = tokio::sync::watch::channel::<Option<PeerTaskId>>(None);
                let watch = dummy_rx.clone();
                let src = Source::failed("peer", e);
                (src, watch)
            }
        };

        // 3. Cancel plumbing: a watch flag the coordinator observes, and one
        //    "finished" flag per source (index-aligned with the sources vec).
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let kiro_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let peer_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = vec![kiro_done.clone(), peer_done.clone()];

        // 4. Run the coordinator on its own task (it OWNS `tx` and is the sole
        //    sender — we never clone `tx`, so the SSE channel closes the instant
        //    the coordinator ends). It returns a `RunOutcome` telling us whether
        //    the caller disconnected mid-stream.
        let coordinator = tokio::spawn(fanout::run_with_cancel(
            vec![kiro_source, peer_source],
            tx,
            cancel_rx,
            finished,
        ));

        // 4b. Finished-source claimer: when a source's stream ENDS, claim its
        //     per-source guard key so NEITHER the supervisor NOR a racing
        //     `cancel_task()` ever cancels an already-finished source. This is what
        //     makes "a finished source is a cancel no-op" hold across both cancel
        //     paths (the supervisor's flag check covers itself; this claim covers
        //     cancel_task's direct path). It exits once both keys are claimed.
        spawn_finished_claimer(
            guard.clone(),
            task.clone(),
            kiro_done.clone(),
            peer_done.clone(),
        );

        // 5. Supervisor: race the coordinator finishing against an inbound
        //    CancelTask (the `request_cancel` latch). On a CancelTask we cancel
        //    BOTH sources (Kiro immediately by its known session; peer latched via
        //    its watch), each guarded + finished-aware, then flip the cancel flag.
        //    If the coordinator finishes FIRST with `Disconnected` (caller dropped
        //    the SSE receiver mid-stream) we cancel any surviving sources too.
        let mut peer_watch = peer_watch;
        tokio::select! {
            // (i) coordinator ended on its own. If it was a mid-stream disconnect,
            //     cancel any surviving sources (finished ones are a no-op).
            joined = coordinator => {
                if matches!(joined, Ok(fanout::RunOutcome::Disconnected)) {
                    cancel_fanout_sources(
                        kiro_backend.as_ref(), &delegation, &store, &guard, &task,
                        &session, &mut peer_watch, &kiro_done, &peer_done,
                    )
                    .await;
                }
            }
            // (ii) an inbound CancelTask latched cancel_requested.
            _ = poll_cancel_requested(store.as_ref(), &task) => {
                cancel_fanout_sources(
                    kiro_backend.as_ref(), &delegation, &store, &guard, &task,
                    &session, &mut peer_watch, &kiro_done, &peer_done,
                )
                .await;
                let _ = cancel_tx.send(true);
            }
        }
    });
}

fn detached_deps(srv: &Arc<InboundServer>) -> bridge_coordinator::detached::DetachedDeps {
    bridge_coordinator::detached::DetachedDeps {
        task_store: srv.task_store().clone(),
        executor: srv.executor().clone(),
        workflows: srv.workflows().clone(),
        workflow_cancels: srv.workflow_cancels().clone(),
        progress_hubs: srv.progress_hubs().clone(),
        clock: Arc::new(bridge_coordinator::clock::SystemClock),
        observer: srv.coordinator().observer(),
        workflow_history: srv.coordinator().workflow_history(),
        workflow_admission: srv.coordinator().workflow_admission(),
    }
}

pub fn batch_deps(srv: &Arc<InboundServer>) -> Option<BatchDeps> {
    let runtime = srv.batch().clone()?;
    let allowed_cwd_root = match srv.allowed_cwd_root.as_deref() {
        Some(root) => Some(SessionCwd::parse(root).ok()?),
        None => None,
    };
    Some(BatchDeps {
        detached: detached_deps(srv),
        runtime,
        allowed_cwd_root,
    })
}

/// Test-support constructor (#10 slice 7): compose a `Coordinator` from fake parts so a
/// test builder can hand it to [`InboundServer::from_coordinator`]. Builds a REAL
/// `SessionManager` over the fake registry (the "fake" is a real SM over fakes; the SM
/// is MANDATORY now). `permission_registry`, when present, is wired onto BOTH the SM and
/// the Coordinator (mirroring the serve path). `allowed_cwd_root` is the Coordinator's own
/// cwd-gate root (parsed here); the adapter keeps its separate `Option<String>` gate.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn coordinator_over(
    registry: Arc<dyn AgentRegistry>,
    session_store: Arc<dyn SessionStore>,
    policy: Arc<dyn PolicyEngine>,
    executor: Option<Arc<bridge_workflow::executor::WorkflowExecutor>>,
    workflows: HashMap<bridge_core::ids::WorkflowId, Arc<bridge_workflow::graph::WorkflowGraph>>,
    task_store: Arc<dyn bridge_core::task_store::TaskStore>,
    permission_registry: Option<Arc<PermissionRegistry>>,
    allowed_cwd_root: Option<String>,
    batch: Option<BatchRuntime>,
) -> Arc<bridge_coordinator::Coordinator> {
    let mut sm = crate::session_manager::SessionManager::new(
        registry.clone(),
        std::time::Duration::from_secs(60),
    );
    if let Some(reg) = &permission_registry {
        sm = sm.with_permission_registry(Arc::clone(reg));
    }
    let clock: Arc<dyn bridge_coordinator::clock::Clock> =
        Arc::new(bridge_coordinator::clock::SystemClock);
    let allowed_cwd_root =
        allowed_cwd_root.map(|r| SessionCwd::parse(&r).expect("test allowed_cwd_root parses"));
    let coord = bridge_coordinator::Coordinator::new(
        Arc::new(sm),
        executor,
        Arc::new(workflows),
        task_store,
        session_store,
        policy,
        registry,
        clock,
        allowed_cwd_root,
        batch,
        Arc::new(bridge_observ::NoopObserver),
        3,
    );
    // Test support must opt into a ledger explicitly when durable evidence is
    // relevant; never make a public constructor look production-safe by silently
    // substituting process-local history.
    let coord = coord.with_workflow_history(Err(
        bridge_core::workflow_history::LedgerUnavailableReason::Open,
    ));
    let coord = match permission_registry {
        Some(reg) => coord.with_permission_registry(reg),
        None => coord,
    };
    Arc::new(coord)
}
/// Test-support variant that requires the caller to make the workflow-history
/// selection explicit. Production wiring must select its owner-private platform
/// ledger before constructing the coordinator; this seam exists only so external
/// integration tests can deliberately opt into process-local history.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn coordinator_over_with_workflow_history(
    registry: Arc<dyn AgentRegistry>,
    session_store: Arc<dyn SessionStore>,
    policy: Arc<dyn PolicyEngine>,
    executor: Option<Arc<bridge_workflow::executor::WorkflowExecutor>>,
    workflows: HashMap<bridge_core::ids::WorkflowId, Arc<bridge_workflow::graph::WorkflowGraph>>,
    task_store: Arc<dyn bridge_core::task_store::TaskStore>,
    permission_registry: Option<Arc<PermissionRegistry>>,
    allowed_cwd_root: Option<String>,
    batch: Option<BatchRuntime>,
    workflow_history: Result<
        Arc<dyn bridge_core::workflow_history::WorkflowHistoryStore>,
        bridge_core::workflow_history::LedgerUnavailableReason,
    >,
) -> Arc<bridge_coordinator::Coordinator> {
    let coordinator = coordinator_over(
        registry,
        session_store,
        policy,
        executor,
        workflows,
        task_store,
        permission_registry,
        allowed_cwd_root,
        batch,
    );
    Arc::new(
        Arc::try_unwrap(coordinator)
            .unwrap_or_else(|_| panic!("fresh test coordinator must have one owner"))
            .with_workflow_history(workflow_history),
    )
}

/// Test-only convenience wrapper whose name makes the process-local ledger
/// choice explicit at every call site.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn test_coordinator_over_in_memory_history(
    registry: Arc<dyn AgentRegistry>,
    session_store: Arc<dyn SessionStore>,
    policy: Arc<dyn PolicyEngine>,
    executor: Option<Arc<bridge_workflow::executor::WorkflowExecutor>>,
    workflows: HashMap<bridge_core::ids::WorkflowId, Arc<bridge_workflow::graph::WorkflowGraph>>,
    task_store: Arc<dyn bridge_core::task_store::TaskStore>,
    permission_registry: Option<Arc<PermissionRegistry>>,
    allowed_cwd_root: Option<String>,
    batch: Option<BatchRuntime>,
) -> Arc<bridge_coordinator::Coordinator> {
    coordinator_over_with_workflow_history(
        registry,
        session_store,
        policy,
        executor,
        workflows,
        task_store,
        permission_registry,
        allowed_cwd_root,
        batch,
        Ok(Arc::new(
            bridge_core::workflow_history::MemoryWorkflowHistoryStore::new(),
        )),
    )
}

/// Test-only seam: spawn the runner with a fresh token and an empty seed.
#[doc(hidden)]
pub async fn spawn_detached_workflow_for_test(
    srv: &Arc<InboundServer>,
    task: TaskId,
    text_parts: Vec<String>,
    wf_id: bridge_core::ids::WorkflowId,
) -> tokio::task::JoinHandle<bool> {
    bridge_coordinator::detached::spawn_detached_workflow_for_test(
        &detached_deps(srv),
        task,
        text_parts,
        wf_id,
    )
    .await
}

/// Test-only seam that takes an explicit token (so a cancel test can fire it).
#[doc(hidden)]
pub async fn spawn_detached_workflow_with_token_for_test(
    srv: &Arc<InboundServer>,
    task: TaskId,
    text_parts: Vec<String>,
    wf_id: bridge_core::ids::WorkflowId,
    token: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<bool> {
    bridge_coordinator::detached::spawn_detached_workflow_with_token_for_test(
        &detached_deps(srv),
        task,
        text_parts,
        wf_id,
        token,
    )
    .await
}

/// Boot-time crash-resume scan (W3b Task 10a). Thin adapter kept in the inbound
/// surface while the implementation lives in bridge-coordinator.
pub async fn resume_working_tasks(srv: &Arc<InboundServer>, cap: u32) -> Result<(), BridgeError> {
    srv.coordinator().resume_with_cap(cap).await
}

/// Background claimer: as each fan-out source's stream ENDS (its `*_done` flag
/// flips true), claim that source's per-source guard key (`"{task}:kiro"` /
/// `"{task}:peer"`). Claiming the key makes any later `try_win_*` for it return
/// `false`, so a finished source is never cancelled — by the supervisor OR by a
/// racing `cancel_task()`. Polls on a short interval (mirrors
/// `poll_cancel_requested`) and exits once both keys are claimed.
fn spawn_finished_claimer(
    guard: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    task: TaskId,
    kiro_done: Arc<std::sync::atomic::AtomicBool>,
    peer_done: Arc<std::sync::atomic::AtomicBool>,
) {
    tokio::spawn(async move {
        let mut kiro_claimed = false;
        let mut peer_claimed = false;
        loop {
            if !kiro_claimed && kiro_done.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = try_win_cancel_key(&guard, format!("{}:kiro", task.as_str())).await;
                kiro_claimed = true;
            }
            if !peer_claimed && peer_done.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = try_win_cancel_key(&guard, format!("{}:peer", task.as_str())).await;
                peer_claimed = true;
            }
            if kiro_claimed && peer_claimed {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    });
}

/// Cancel BOTH fan-out sources on a cancel trigger: the Kiro session immediately
/// by its known `session` (never awaiting the peer id) and the peer via its watch
/// (latched if the id is not yet known). Each source is guarded by a per-source
/// key (`"{task}:kiro"` / `"{task}:peer"`) so it is cancelled exactly once across
/// the supervisor and `cancel_task()`, and a source whose stream already FINISHED
/// is a cancel no-op.
#[allow(clippy::too_many_arguments)]
async fn cancel_fanout_sources(
    // The HELD local backend (the same resolved instance that drove the prompt).
    // `None` when the local source failed to resolve — there is then nothing to cancel.
    backend: Option<&Arc<dyn AgentBackend>>,
    delegation: &Arc<dyn DelegationPort>,
    store: &Arc<dyn SessionStore>,
    guard: &Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    task: &TaskId,
    session: &SessionId,
    peer_watch: &mut tokio::sync::watch::Receiver<Option<PeerTaskId>>,
    kiro_done: &std::sync::atomic::AtomicBool,
    peer_done: &std::sync::atomic::AtomicBool,
) {
    // Latch first so a not-yet-known peer id is covered by spawn-style appliers.
    let _ = store.request_cancel(task).await;

    // Kiro: cancel IMMEDIATELY by its known session, unless its stream finished.
    // Use the HELD instance (never re-resolved) so a cmd-change reload can't cancel
    // a different backend than the one running the prompt.
    if let Some(backend) = backend {
        if !kiro_done.load(std::sync::atomic::Ordering::SeqCst)
            && try_win_cancel_key(guard, format!("{}:kiro", task.as_str())).await
        {
            let _ = backend.cancel(session).await;
        }
    }

    // Peer: cancel via its watch (latched if the id is not yet known), unless its
    // stream finished. Guarded by the per-source key.
    if peer_done.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let current = peer_watch.borrow().clone();
    if let Some(peer) = current {
        if try_win_cancel_key(guard, format!("{}:peer", task.as_str())).await {
            let _ = delegation.cancel(&peer).await;
        }
        return;
    }
    // Peer id not yet known: wait briefly for it, else rely on the request_cancel
    // latch (the unary/streaming peer-id appliers honor it once the id appears).
    if peer_watch.changed().await.is_ok() {
        let next = peer_watch.borrow().clone();
        if let Some(peer) = next {
            if try_win_cancel_key(guard, format!("{}:peer", task.as_str())).await {
                let _ = delegation.cancel(&peer).await;
            }
        }
    }
}

/// Adapt the mpsc receiver into a stream of `Result<SseEvent, Infallible>`.
/// Each translated [`Event`] becomes one SSE frame; backend errors become a
/// single `error` frame so the client sees a terminal signal.
fn sse_event_stream_guarded(
    mut rx: tokio::sync::mpsc::Receiver<Result<Event, BridgeError>>,
    task_id: String,
    context_id: String,
    admission: Option<crate::drain::AdmissionGuard>,
) -> impl Stream<Item = Result<SseEvent, std::convert::Infallible>> {
    async_stream::stream! {
        let _admission = admission;
        while let Some(item) = rx.recv().await {
            match item {
                Ok(ev) => {
                    if let Some(event) = event_to_sse(&ev, &task_id, &context_id) {
                        yield Ok(event);
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "workflow stream error");
                    let mut frame = json!({ "kind": "error", "text": error.client_message() });
                    if let Some(reason) = refusal_reason(&error) {
                        frame["reason"] = json!(reason);
                    }
                    yield Ok(SseEvent::default()
                        .event("error")
                        .json_data(frame)
                        .expect("serde_json::Value serializes"));
                }
            }
        }
    }
}

fn attempt_identity_from_params(
    params: &Value,
    require_task_binding: bool,
) -> Result<bridge_core::ids::AttemptIdentity, BridgeError> {
    let metadata = params
        .pointer("/message/metadata")
        .and_then(Value::as_object)
        .ok_or(BridgeError::InvalidRequest {
            field: "execution_id",
        })?;
    let execution = metadata
        .get("a2a-bridge.execution_id")
        .and_then(Value::as_str)
        .ok_or(BridgeError::InvalidRequest {
            field: "execution_id",
        })?;
    let attempt = metadata
        .get("a2a-bridge.attempt_id")
        .and_then(Value::as_str)
        .ok_or(BridgeError::InvalidRequest {
            field: "attempt_id",
        })?;
    let execution_id = bridge_core::ids::ExecutionId::parse(execution)?;
    let attempt_id = bridge_core::ids::AttemptId::parse(attempt)?;
    if require_task_binding {
        let task = params
            .pointer("/message/taskId")
            .and_then(Value::as_str)
            .ok_or(BridgeError::InvalidRequest { field: "taskId" })?;
        if task != execution_id.as_str() {
            return Err(BridgeError::InvalidRequest {
                field: "taskId/execution_id mismatch",
            });
        }
    }
    Ok(bridge_core::ids::AttemptIdentity {
        execution_id,
        attempt_id,
        ordinal: 0,
        parent_attempt_id: None,
    })
}

async fn reserve_direct_unary(
    srv: &InboundServer,
    params: &Value,
    routed: &RoutedCall,
) -> Result<bridge_coordinator::DirectAttemptHandle, BridgeError> {
    let identity = attempt_identity_from_params(params, true)?;
    let (route_kind, agent) = match &routed.target {
        RouteTarget::Local(agent) => ("a2a_local", agent.clone()),
        RouteTarget::Delegate => (
            "a2a_delegate",
            AgentId::parse("unresolved").expect("fixed unresolved agent id is valid"),
        ),
        RouteTarget::Fanout => (
            "a2a_fanout",
            AgentId::parse("unresolved").expect("fixed unresolved agent id is valid"),
        ),
        RouteTarget::Workflow(_) => (
            "a2a_workflow",
            AgentId::parse("unresolved").expect("fixed unresolved agent id is valid"),
        ),
    };
    let (fingerprint, configured_complete) =
        srv.coordinator
            .direct_workload_fingerprint(&agent, routed.overrides.as_ref(), route_kind);
    srv.coordinator
        .admit_direct_attempt(
            identity,
            bridge_core::workflow_history::ExecutionSurface::DirectUnary,
            "direct",
            fingerprint,
            configured_complete,
        )
        .await
}

fn identity_refusal_response(id: Value, error: &BridgeError, params: &Value) -> Response {
    let bounded = |key: &str| {
        params
            .pointer(&format!("/message/metadata/{key}"))
            .and_then(Value::as_str)
            .map(|value| value.chars().take(96).collect::<String>())
    };
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": JSONRPC_INVALID_REQUEST,
                "message": error.client_message(),
                "data": {
                    "execution_id": bounded("a2a-bridge.execution_id"),
                    "attempt_id": bounded("a2a-bridge.attempt_id"),
                    "task_id": params
                        .pointer("/message/taskId")
                        .and_then(Value::as_str)
                        .map(|value| value.chars().take(96).collect::<String>()),
                    "request_task_id": params.get("taskId").and_then(Value::as_str)
                        .map(|value| value.chars().take(96).collect::<String>()),
                    "pre_effect": true
                }
            }
        })),
    )
        .into_response()
}

fn attempt_identity_metadata(
    identity: &bridge_core::ids::AttemptIdentity,
    telemetry_unavailable: Option<bridge_core::workflow_history::LedgerUnavailableReason>,
) -> std::collections::HashMap<String, Value> {
    std::collections::HashMap::from([
        (
            "execution_id".to_owned(),
            identity.execution_id.as_str().into(),
        ),
        ("attempt_id".to_owned(), identity.attempt_id.as_str().into()),
        ("attempt_ordinal".to_owned(), identity.ordinal.into()),
        (
            "parent_attempt_id".to_owned(),
            serde_json::to_value(&identity.parent_attempt_id).unwrap_or_default(),
        ),
        (
            "telemetry_unavailable".to_owned(),
            serde_json::to_value(telemetry_unavailable).unwrap_or_default(),
        ),
    ])
}

async fn durable_task_metadata(
    store: &Arc<dyn bridge_core::task_store::TaskStore>,
    task: &TaskId,
    locator: Option<&bridge_core::task_store::TaskAttemptLocator>,
) -> Result<Option<std::collections::HashMap<String, Value>>, BridgeError> {
    let mut metadata = locator
        .map(|locator| attempt_identity_metadata(&locator.identity, locator.telemetry_unavailable))
        .unwrap_or_default();
    let evidence = store.workflow_task_evidence(task).await?;
    if let Some(outcome) = evidence.workflow_outcome {
        metadata.insert(
            "a2a-bridge.workflow-outcome".into(),
            Value::String(outcome.as_str().into()),
        );
    }
    if let Some(trigger) = evidence.policy_trigger_json {
        metadata.insert("a2a-bridge.policy-trigger".into(), Value::String(trigger));
    }
    let nodes = store.node_terminal_evidence(task).await?;
    if !nodes.is_empty() {
        metadata.insert(
            "a2a-bridge.nodes".into(),
            serde_json::to_value(nodes).map_err(|_| BridgeError::StoreFailure)?,
        );
    }
    Ok((!metadata.is_empty()).then_some(metadata))
}

/// Turn telemetry for one served unary turn (#47), with the streaming producer's
/// `ttft`/`last_usage` bookkeeping. [`Self::start`] records `TurnStarted`; exactly one
/// `TurnFinished` + `UsageFinalized` pair follows, from [`Self::finish`] on every in-band
/// exit or, when the unary request future is dropped mid-turn (client disconnect), from
/// `Drop` as `Canceled` with the last usage seen, so the in-flight gauge never leaks.
struct UnaryTurnMetrics {
    observer: Arc<dyn bridge_core::ports::Observer>,
    ctx: bridge_core::ports::TurnContext,
    started: std::time::Instant,
    ttft: Option<std::time::Duration>,
    last_usage: Option<bridge_core::orch::UsageSnapshot>,
    finished: bool,
}

impl UnaryTurnMetrics {
    fn start(
        observer: Arc<dyn bridge_core::ports::Observer>,
        ctx: bridge_core::ports::TurnContext,
    ) -> Self {
        let started = std::time::Instant::now();
        observer.record(&bridge_core::ports::ObsEvent::TurnStarted { ctx: &ctx });
        Self {
            observer,
            ctx,
            started,
            ttft: None,
            last_usage: None,
            finished: false,
        }
    }

    fn observe_usage(&mut self, snap: &bridge_core::orch::UsageSnapshot) {
        self.last_usage = Some(snap.clone());
    }

    /// A non-usage event (content or error) reached the turn: the first one sets `ttft`.
    fn observe_content(&mut self) {
        if self.ttft.is_none() {
            self.ttft = Some(self.started.elapsed());
        }
    }

    /// The streaming producer's outcome mapping over a collected unary turn: a Canceled
    /// terminal (translator-emitted or force-reset abort) wins, then any error.
    fn outcome(
        collected: &[Result<Event, bridge_core::translator::AccountingFailureV1>],
    ) -> bridge_core::ports::TurnOutcome {
        let canceled = collected.iter().any(|ev| {
            matches!(ev, Ok(e) if e.kind() == &EventKind::Terminal
                && e.outcome() == Some(TaskOutcome::Canceled))
        });
        if canceled {
            bridge_core::ports::TurnOutcome::Canceled
        } else if collected.iter().any(Result::is_err) {
            bridge_core::ports::TurnOutcome::Failed(bridge_core::ports::FailureClass::Other)
        } else {
            bridge_core::ports::TurnOutcome::Success
        }
    }

    fn finish(&mut self, outcome: &bridge_core::ports::TurnOutcome) {
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        self.observer
            .record(&bridge_core::ports::ObsEvent::TurnFinished {
                ctx: &self.ctx,
                latency: self.started.elapsed(),
                ttft: self.ttft,
                outcome,
            });
        self.observer
            .record(&bridge_core::ports::ObsEvent::UsageFinalized {
                ctx: &self.ctx,
                usage: self.last_usage.as_ref(),
                fin: bridge_core::ports::UsageFinalization::TurnFinal,
            });
    }
}

impl Drop for UnaryTurnMetrics {
    fn drop(&mut self) {
        self.finish(&bridge_core::ports::TurnOutcome::Canceled);
    }
}

/// Unary path: run the same pipeline but collect events into one JSON response.
async fn unary_message(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    // Authentication and authorization deliberately precede all caller identity
    // parsing. An unauthenticated request cannot use malformed locator fields as
    // an oracle and never receives those fields echoed in an identity refusal.
    if let Err(error) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &error);
    }
    let Some(_admission) = srv.drain.try_admit() else {
        return draining_response(id);
    };
    let supplied_identity = match attempt_identity_from_params(&params, true) {
        Ok(identity) => identity,
        Err(error) => return identity_refusal_response(id, &error, &params),
    };

    let mut routed = match srv.gate_before_direct_admission(&headers, &params) {
        Ok(r) => r,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    if routed.task.as_str() != supplied_identity.execution_id.as_str() {
        return identity_refusal_response(
            id,
            &BridgeError::InvalidRequest {
                field: "routed taskId/execution_id mismatch",
            },
            &params,
        );
    }
    if routed.context_id.is_some() && matches!(&routed.target, RouteTarget::Workflow(_)) {
        return bridge_err_to_jsonrpc(
            id,
            &BridgeError::InvalidRequest {
                field: "contextId is not supported for this route",
            },
        );
    }

    if srv.coordinator().has_budget_policy() && routed.default_route_deferred {
        let target = task_meta_from_params(&params).and_then(|meta| srv.route.route(&meta));
        match target {
            Ok(target) => {
                routed.target = target;
                routed.default_route_deferred = false;
            }
            Err(error) => return bridge_err_to_jsonrpc(id, &error),
        }
    }
    if matches!(routed.target, RouteTarget::Fanout | RouteTarget::Delegate)
        || (srv.coordinator().has_budget_policy()
            && routed.context_id.is_none()
            && matches!(routed.target, RouteTarget::Local(_))
            && srv.bindings().lock().await.contains_key(&routed.task))
    {
        if let Err(error) = srv.coordinator().refuse_governed_unsupported_route() {
            return bridge_err_to_jsonrpc(id, &error);
        }
    }

    let direct_history = if matches!(&routed.target, RouteTarget::Workflow(_)) {
        None
    } else {
        match reserve_direct_unary(&srv, &params, &routed).await {
            Ok(history) => Some(history),
            Err(error) => return identity_refusal_response(id, &error, &params),
        }
    };

    let mut direct_history = direct_history;
    if routed.default_route_deferred {
        let task_meta = match task_meta_from_params(&params) {
            Ok(meta) => meta,
            Err(error) => return bridge_err_to_jsonrpc(id, &error),
        };
        let target = match srv.route.route(&task_meta) {
            Ok(RouteTarget::Local(agent))
                if routed.handoff_from.is_none() || Some(&agent) == task_meta.agent.as_ref() =>
            {
                RouteTarget::Local(agent)
            }
            Ok(_) => {
                let route_error = BridgeError::InvalidRequest {
                    field: "deferred default route",
                };
                if let Some(history) = direct_history.as_mut() {
                    if let Err(durable_error) = history
                        .finish("failed", "route_failed", true, "not_needed")
                        .await
                    {
                        return bridge_err_to_jsonrpc(id, &durable_error);
                    }
                }
                return bridge_err_to_jsonrpc(id, &route_error);
            }
            Err(route_error) => {
                if let Some(history) = direct_history.as_mut() {
                    if let Err(durable_error) = history
                        .finish("failed", "route_failed", true, "not_needed")
                        .await
                    {
                        return bridge_err_to_jsonrpc(id, &durable_error);
                    }
                }
                return bridge_err_to_jsonrpc(id, &route_error);
            }
        };
        routed.target = target;
        routed.default_route_deferred = false;
    }

    route_admitted_message(
        srv,
        id,
        params,
        routed,
        supplied_identity,
        direct_history,
        ServedEventOutput::default(),
    )
    .await
}

/// Task ownership spans resolution, when neither a binding nor PendingCold exists.
struct ServedFallbackCancel {
    srv: Arc<InboundServer>,
    task: TaskId,
    control: Arc<bridge_coordinator::dispatch::ColdAbortControl>,
}
impl ServedFallbackCancel {
    fn register(
        srv: &Arc<InboundServer>,
        task: &TaskId,
        control: &Arc<bridge_coordinator::dispatch::ColdAbortControl>,
    ) -> Self {
        let mut controls = srv.fallback_cancels.lock().unwrap();
        if let std::collections::hash_map::Entry::Vacant(slot) = controls.entry(task.clone()) {
            slot.insert(control.clone());
        } else {
            control.token.cancel(); // Another incarnation already owns task cancellation.
        }
        Self {
            srv: srv.clone(),
            task: task.clone(),
            control: control.clone(),
        }
    }
}
impl Drop for ServedFallbackCancel {
    fn drop(&mut self) {
        let mut controls = self.srv.fallback_cancels.lock().unwrap();
        if controls
            .get(&self.task)
            .is_some_and(|now| Arc::ptr_eq(now, &self.control))
        {
            controls.remove(&self.task);
        }
    }
}

/// SSE commits events immediately; exposure remains sticky after the receiver drains.
#[derive(Default)]
struct ServedEventOutput {
    tx: Option<tokio::sync::mpsc::Sender<Result<Event, BridgeError>>>,
    routing: Option<bridge_core::fallback_runtime::FrozenFallbackInvocationV1>,
    exposed: bool,
    unary_leg: bool,
    streaming_leg: bool,
    client_tx: Option<tokio::sync::mpsc::Sender<Result<Event, BridgeError>>>,
    fallback_control: Option<Arc<bridge_coordinator::dispatch::ColdAbortControl>>,
}
impl ServedEventOutput {
    async fn forward(&mut self, event: Event) {
        if let Some(tx) = &self.tx {
            if tx.send(Ok(event)).await.is_ok() {
                self.exposed |= !self.unary_leg || self.streaming_leg;
            }
        }
    }
    async fn terminal(&self, outcome: TaskOutcome) {
        if self.unary_leg {
            return;
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(Ok(Event::terminal(outcome))).await;
        }
    }
    async fn error(&self, id: Value, error: &BridgeError) -> Response {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Err(error.clone())).await;
            self.terminal(TaskOutcome::Failed).await;
        }
        bridge_err_to_jsonrpc(id, error)
    }
    fn transition(
        &self,
        run: bridge_core::fallback_runtime::FrozenFallbackInvocationV1,
        failure: bridge_core::translator::AccountingFailureV1,
        canceled: bool,
        admit: impl FnOnce(
            &bridge_core::routing::FallbackCandidateV1,
        ) -> Result<bridge_core::routing::FallbackCandidateV1, BridgeError>,
    ) -> Result<
        (
            bridge_core::fallback_runtime::FrozenFallbackInvocationV1,
            bridge_core::routing::FallbackCandidateV1,
        ),
        bridge_core::translator::AccountingFailureV1,
    > {
        if self.exposed {
            return Err(failure);
        }
        run.transition(failure, canceled, admit)
    }
}

async fn route_admitted_message(
    srv: Arc<InboundServer>,
    id: Value,
    params: Value,
    routed: RoutedCall,
    supplied_identity: bridge_core::ids::AttemptIdentity,
    mut direct_history: Option<bridge_coordinator::DirectAttemptHandle>,
    output: ServedEventOutput,
) -> Response {
    if let RouteTarget::Fanout = routed.target {
        return unary_fanout_message(srv, id, routed, supplied_identity, direct_history).await;
    }
    run_admitted_message(
        srv,
        id,
        params,
        routed,
        supplied_identity,
        &mut direct_history,
        output,
    )
    .await
}

/// Shared local candidate driver; fan-out legs suppress their candidate terminals.
async fn run_admitted_message(
    srv: Arc<InboundServer>,
    id: Value,
    params: Value,
    mut routed: RoutedCall,
    supplied_identity: bridge_core::ids::AttemptIdentity,
    direct_history: &mut Option<bridge_coordinator::DirectAttemptHandle>,
    mut output: ServedEventOutput,
) -> Response {
    let mut cleanup_disposition = "unknown";
    let mut detached_cleanup: Option<bridge_coordinator::dispatch::DetachedWarmCleanup> = None;
    let mut child_liveness = bridge_core::terminal_evidence::AcpChildLiveness::Unknown;

    // Governed local dispatch publishes only after admission. Unsupported workflows
    // and preparation refusals must not leave a synthetic WORKING task behind. Cold
    // local dispatch publishes its actual key under the binding lock.
    if !srv.coordinator().has_budget_policy()
        && (!matches!(routed.target, RouteTarget::Local(_)) || routed.context_id.is_some())
    {
        let _ = srv.store.put(&routed.task, &routed.session).await;
    }

    let route_was_local = matches!(&routed.target, RouteTarget::Local(_));
    let mut candidate_agent = local_agent_id(&srv, &routed.target);
    let mut routing = if route_was_local
        && routed.context_id.is_none()
        && !srv.bindings().lock().await.contains_key(&routed.task)
        && matches!(srv.store.session_for(&routed.task).await, Ok(None))
    {
        if output.tx.is_some() {
            output.routing.take()
        } else {
            srv.coordinator().freeze_direct_fallback(
                &candidate_agent,
                &routed.overrides.clone().unwrap_or_default(),
                routed.session_cwd.as_ref(),
            )
        }
    } else {
        None
    };
    let mut admitted_entry = routing.as_ref().and_then(|run| {
        srv.coordinator().admit_served_candidate_with_billing(
            run.source(),
            &routed.overrides.clone().unwrap_or_default(),
            routed.session_cwd.as_ref(),
        )
    });
    if (routing.is_some() && admitted_entry.is_none()) || output.routing.is_some() {
        if output.unary_leg {
            return output
                .error(
                    id,
                    &BridgeError::ConfigMismatch {
                        field: "fallback source admission",
                    },
                )
                .await;
        }
        let failure = bridge_coordinator::Coordinator::finish_direct_preparation_failure(
            direct_history.as_mut(),
            BridgeError::ConfigMismatch {
                field: "fallback source admission",
            }
            .into(),
            false,
        )
        .await;
        return output.error(id, &failure.surfaced_error()).await;
    }
    let scope_guard = routing.as_ref().map(|run| run.scope_guard());
    let mut provider_resolution = None;
    let fallback_active = routing.is_some();
    let fallback_control = fallback_active.then(|| {
        output.fallback_control.take().unwrap_or_else(|| {
            Arc::new(bridge_coordinator::dispatch::ColdAbortControl::new(
                Default::default(),
            ))
        })
    });
    // A fan-out owns this same control before the initial barrier and
    // retains it through both logical legs, including peer-only work.
    let _fallback_cancel = fallback_control
        .as_ref()
        .filter(|_| !output.unary_leg)
        .map(|control| ServedFallbackCancel::register(&srv, &routed.task, control));
    if fallback_active {
        if let Some(history) = direct_history.as_mut() {
            history.begin_multi_provider_terminal();
        }
    }
    let mut preceding: Option<bridge_core::translator::AccountingFailureV1> = None;

    // Collect the same event stream the streaming path produces, into one JSON
    // response. Local drives the translator; Delegate drives the delegation.
    let collected: Vec<Result<Event, bridge_core::translator::AccountingFailureV1>> = match routed
        .target
    {
        RouteTarget::Local(_) => loop {
            if fallback_control
                .as_ref()
                .is_some_and(|control| control.token.is_cancelled())
                || output
                    .client_tx
                    .as_ref()
                    .or(output.tx.as_ref())
                    .is_some_and(|tx| tx.is_closed())
                || (fallback_active
                    && srv
                        .store
                        .cancel_requested(&routed.task)
                        .await
                        .unwrap_or(true))
            {
                break preceding.take().map_or_else(
                    || vec![Ok(Event::terminal(TaskOutcome::Canceled))],
                    |failure| vec![Err(failure)],
                );
            }
            // First-message dispatch: resolve the routed agent, apply its effective
            // config, and bind the task (or reuse a follow-up binding). An unknown
            // agent surfaces as a JSON-RPC error. The dispatch's BindingGuard binds
            // for the call's DURATION (so an interleaved cancel finds the binding) and
            // is dropped at the end of this scope → eviction after `collect().await`.
            // A follow-up reuses the binding and carries no guard (no premature evict).
            let diagnostic = direct_diagnostic_observer();
            let admission =
                admitted_entry
                    .clone()
                    .zip(scope_guard.clone())
                    .map(|((entry, billing), scope)| {
                        (
                            entry,
                            billing,
                            scope,
                            fallback_control.clone().unwrap(),
                            output.unary_leg,
                        )
                    });
            let dispatch = Box::pin(accounted_local_dispatch(
                &srv,
                &candidate_agent,
                &routed,
                diagnostic.clone(),
                supplied_identity.clone(),
                output.tx.as_ref(),
                admission.as_ref(),
            ))
            .await;
            let dispatch = match dispatch {
                Ok(d) => d,
                Err(e) => {
                    if let Some(mut original) = preceding.take() {
                        original.persistence = e
                            .persistence
                            .or_else(|| (!fallback_refusal(&e.original)).then_some(e.original));
                        break vec![Err(original)];
                    }
                    let e = if output.unary_leg {
                        e
                    } else {
                        bridge_coordinator::Coordinator::finish_direct_preparation_failure(
                            direct_history.as_mut(),
                            e,
                            srv.coordinator().has_budget_policy(),
                        )
                        .await
                    };
                    if e.preparation_exit
                        == bridge_core::translator::AccountingPreparationExitV1::Canceled
                        && e.persistence.is_none()
                    {
                        output.terminal(TaskOutcome::Canceled).await;
                        return jsonrpc_ok(
                            id,
                            json!({
                                "task": {
                                    "id": routed.task.as_str(),
                                    "state": "TASK_STATE_CANCELED",
                                    "metadata": attempt_identity_metadata(&supplied_identity, None),
                                },
                                "artifact": { "text": "" },
                                "status": [],
                            }),
                        );
                    }
                    return output.error(id, &e.surfaced_error()).await;
                }
            };
            let observation = if fallback_active {
                match direct_history
                    .as_ref()
                    .unwrap()
                    .served_provider_observation(
                        dispatch.backend.clone(),
                        &dispatch.session,
                        &dispatch.obs_ctx.turn_id,
                    ) {
                    Ok(observation) => Some(observation),
                    Err(error) => {
                        let failure = bridge_core::translator::AccountingFailureV1::from(error)
                            .settle(dispatch.usage)
                            .await;
                        break vec![Err(failure)];
                    }
                }
            } else {
                None
            };
            if let Some((backend, _)) = &observation {
                let registry = srv.registry().clone();
                let entry = admitted_entry.clone().unwrap();
                let scope = scope_guard.clone().unwrap();
                let control = fallback_control.clone().unwrap();
                let lease = dispatch.lease.clone().unwrap();
                backend.set_poll_guard(Arc::new(move || {
                    let permit = control
                        .first_poll
                        .clone()
                        .try_lock_owned()
                        .map_err(|_| BridgeError::SessionExpired)?;
                    if lease.is_retired()
                        || !scope()
                        || !registry
                            .entry_snapshot(&entry.0.id)
                            .is_some_and(|now| Arc::ptr_eq(&now, &entry.0))
                    {
                        return Err(BridgeError::ConfigMismatch {
                            field: "fallback poll authority",
                        });
                    }
                    if control.token.is_cancelled() {
                        return Err(BridgeError::SessionExpired);
                    }
                    Ok(Some(permit))
                }));
            }
            let prompt_backend: Arc<dyn AgentBackend> = observation
                .as_ref()
                .map_or_else(|| dispatch.backend.clone(), |o| o.0.clone());
            if routed.context_id.is_some() {
                let _ = srv.store.put(&routed.task, &dispatch.session).await;
            }
            // Held until this arm returns; its Drop evicts the binding/lease/stash
            // after the synchronous collect completes.
            let _guard = dispatch.guard;
            let _lease = dispatch.lease;
            let mut warm = dispatch.warm_guard;
            let turn_meta = dispatch.turn_meta.clone();
            // Unary `message/send` is the one path that honours `client_watching`: dropping
            // this request future (the client disconnects) drops the turn's stream, and the
            // ACP driver cancels the prompt when its stream is dropped.
            stage_served_turn(
                dispatch.backend.as_ref(),
                &dispatch.session,
                turn_meta.clone(),
                served_turn_liveness(
                    &routed,
                    !output.streaming_leg && (output.tx.is_none() || output.unary_leg),
                ),
            )
            .await;
            // cancel-tokens F2: the per-turn abort token (a force-reset cancels it).
            let abort = dispatch.abort.clone();
            let mut parts = served_parts(
                routed.handoff_from.is_some(),
                dispatch.seed.as_deref(),
                &dispatch.injects,
                routed.parts.clone(),
            );
            let prefix_capability = dispatch.backend.prefix_attestation_capability();
            let prefix_attestation_request = dispatch
                .turn_meta
                .as_ref()
                .map(|meta| meta.prefix_attestation_request.clone())
                .unwrap_or_default();
            append_attestation_contract_to_last_part(
                &mut parts,
                &prefix_capability,
                &prefix_attestation_request,
            );
            let harvest_audit_store: Arc<dyn bridge_core::harvest::HarvestAuditStore> = Arc::new(
                bridge_core::task_store::TaskStoreHarvestAuditStore::new(srv.task_store().clone()),
            );
            let (activity_recorder, terminal_evidence) = match direct_history.as_ref() {
                Some(_) if observation.is_some() => {
                    let (backend, activity) = observation.as_ref().unwrap();
                    (
                        activity.clone(),
                        backend.clone()
                            as Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink>,
                    )
                }
                Some(history) => {
                    let capability = dispatch.backend.terminal_evidence_capability();
                    if let Some(meta) = turn_meta.as_ref() {
                        if let Err(error) = history.prepare_terminal_evidence(
                            meta.generation,
                            &dispatch.session,
                            &meta.turn_id,
                        ) {
                            let error = bridge_core::translator::AccountingFailureV1::from(error)
                                .settle(dispatch.usage)
                                .await
                                .surfaced_error();
                            return output.error(id, &error).await;
                        }
                        match capability {
                            bridge_core::terminal_evidence::EvidenceCapability::V1 => {
                                history.declare_terminal_evidence(capability);
                            }
                            bridge_core::terminal_evidence::EvidenceCapability::MalformedAdvertisement => {
                                history.configure_malformed_terminal_evidence();
                            }
                            bridge_core::terminal_evidence::EvidenceCapability::Unsupported => {}
                        }
                    } else {
                        match capability {
                            bridge_core::terminal_evidence::EvidenceCapability::V1
                            | bridge_core::terminal_evidence::EvidenceCapability::MalformedAdvertisement => {
                            history.configure_malformed_terminal_evidence();
                            }
                            bridge_core::terminal_evidence::EvidenceCapability::Unsupported => {}
                        }
                    }
                    (
                        history.activity_recorder(),
                        history.terminal_evidence_sink(),
                    )
                }
                None => (
                    Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder)
                        as Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
                    Arc::new(bridge_core::terminal_evidence::SharedTurnEvidence::unsupported())
                        as Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink>,
                ),
            };
            let usage = dispatch.usage.map(|usage| match &observation {
                Some((backend, _)) => usage.with_provider_poll(backend.poll_observation()),
                None => usage,
            });
            let retained =
                if !fallback_active && dispatch.seed.is_none() && dispatch.injects.is_empty() {
                    let meta = turn_meta.clone().map(|m| TurnMeta {
                        liveness: served_turn_liveness(
                            &routed,
                            !output.streaming_leg && (output.tx.is_none() || output.unary_leg),
                        ),
                        ..m
                    });
                    srv.coordinator()
                        .retained_prompt(
                            meta.as_ref(),
                            direct_history.as_ref(),
                            &dispatch.backend,
                            &abort,
                        )
                        .await
                } else {
                    None
                };
            let translator = match usage {
                Some(usage) => Translator::for_turn(prompt_backend.clone(), Some(usage)),
                None => Translator::new(), // Explicit compatibility path without installed accounting.
            }
            .with_retained_prompt(retained)
            .with_transcript(
                srv.session_manager()
                    .transcript(routed.auth.caller_id(), turn_meta.as_ref())
                    .await,
            );
            let mut events = translator.run_observed_with_attempt_telemetry(
                prompt_backend.as_ref(),
                srv.store.as_ref(),
                srv.policy().as_ref(),
                &routed.task,
                &dispatch.session,
                parts,
                diagnostic,
                dispatch.obs_ctx.clone(),
                harvest_audit_store.clone(),
                activity_recorder,
                terminal_evidence.clone(),
            );
            let mut collected = Vec::new();
            // The backend records genuine provider message/thought deltas through the
            // attempt telemetry port. Translated Status and Artifact events are delivery
            // projections and cannot independently prove provider progress.
            let mut prompt_polled = false;
            // Dropped with this future on client disconnect → TurnFinished(Canceled).
            let mut turn_metrics =
                UnaryTurnMetrics::start(srv.coordinator().observer(), dispatch.obs_ctx.clone());
            loop {
                let ev = tokio::select! {
                    biased;
                    // cancel-tokens F2 (L1 — abort arm FIRST, biased): a force-reset cancelled this turn.
                    // Record a Canceled terminal and stop without polling events (pre-first-poll → no re-mint).
                    _ = abort.cancelled() => {
                        if let Some(warm) = warm.as_mut() {
                            warm.observe_exit(WarmCompletionExit::Canceled);
                        }
                        collected.push(Ok(Event::terminal(TaskOutcome::Canceled)));
                        break;
                    }
                    maybe = async {
                        if !prompt_polled {
                            if fallback_active && srv.store.cancel_requested(&routed.task).await.unwrap_or(true) {
                                abort.cancel();
                                return Ok(None);
                            }
                            if let Some(history) = direct_history.as_mut() {
                                // Fan-out persisted the shared barrier before either leg; successors still renew it.
                                if !output.unary_leg || preceding.is_some() { history.mark_prompt_dispatch().await?; }
                                if let Some((backend, _)) = &observation { history.arm_served_provider(backend); }
                            }
                            // Continue directly into events.next() in this poll;
                            // a pre-first-poll cancellation leaves the durable
                            // state at not_dispatched.
                            prompt_polled = true;
                        }
                        Ok::<_, BridgeError>(events.next().await)
                    } => match maybe {
                        Ok(Some(ev)) => ev,
                        Ok(None) => {
                            if abort.is_cancelled() { collected.push(Ok(Event::terminal(TaskOutcome::Canceled))); }
                            break;
                        }
                        Err(error) => {
                            let error = translator.reject_preparation(error.into()).await;
                            if let Some(warm) = warm.as_mut() {
                                warm.observe_exit(WarmCompletionExit::Error(&error.original));
                            }
                            collected.push(Err(error));
                            break;
                        }
                    },
                };
                if let Ok(e) = &ev {
                    if e.kind() == &EventKind::Usage {
                        if let Some(snap) = e.usage_snapshot() {
                            turn_metrics.observe_usage(snap);
                            if let Some(w) = warm.as_ref() {
                                w.record_usage(snap.clone()).await;
                            }
                        }
                        continue; // exclude usage from the unary output
                    }
                    if e.kind() == &EventKind::Terminal
                        && e.outcome() == Some(TaskOutcome::Canceled)
                    {
                        if let Some(warm) = warm.as_mut() {
                            warm.observe_exit(WarmCompletionExit::Canceled);
                        }
                    }
                } else if let Err(error) = &ev {
                    if warm.is_none() && srv.coordinator().has_budget_policy() {
                        cleanup_disposition = error.cleanup.as_str();
                    }
                    if let Some(warm) = warm.as_mut() {
                        // Synchronous fail-closed transition before any later
                        // response serialization or cleanup await.
                        warm.observe_exit(WarmCompletionExit::Error(&error.original));
                    }
                }
                turn_metrics.observe_content();
                if output.tx.is_some() && matches!(&ev, Ok(e) if e.kind() != &EventKind::Terminal) {
                    output.forward(ev.unwrap()).await;
                } else {
                    collected.push(ev);
                }
            }
            turn_metrics.finish(&UnaryTurnMetrics::outcome(&collected));
            drop(events);
            child_liveness = dispatch.backend.bridge_owned_acp_child_liveness();
            if let Some(mut warm) = warm.take() {
                if collected.iter().any(Result::is_err) {
                    // Exact cleanup custody transfers before the durable failure
                    // row is published. Settlement proceeds independently of the
                    // unary response and updates only pending cleanup state.
                    detached_cleanup = Some(warm.transfer_cleanup_custody().await);
                    cleanup_disposition = "pending";
                } else {
                    warm.observe_exit(WarmCompletionExit::Normal);
                    let cleanup_result = warm.complete().await;
                    cleanup_disposition = match &cleanup_result {
                        Ok(disposition) => disposition.as_str(),
                        Err(_) => "failed",
                    };
                    if let Err(cleanup_error) = cleanup_result {
                        collected.push(Err(cleanup_error.into()));
                    }
                }
            }
            if fallback_active {
                terminal_evidence.record_child_liveness(child_liveness);
                provider_resolution = observation
                    .as_ref()
                    .unwrap()
                    .0
                    .resolve_terminal()
                    .filter(|_| collected.iter().all(Result::is_ok));
                if let Some(index) = collected.iter().position(Result::is_err) {
                    let mut failure = collected[index].as_ref().unwrap_err().clone();
                    let observed = observation.as_ref().unwrap().0.observed();
                    observation
                        .as_ref()
                        .unwrap()
                        .0
                        .retain_replay_effects(&mut failure);
                    // Release this exact cold incarnation before selecting or preparing a successor.
                    failure = failure.with_checked_cleanup(
                        dispatch
                            .backend
                            .release_session_checked(&dispatch.session)
                            .await,
                    );
                    cleanup_disposition = failure.cleanup.as_str();
                    if let Some(original) = preceding.take().filter(|_| !observed) {
                        failure = bridge_core::translator::AccountingFailureV1 {
                            persistence: failure.persistence.or_else(|| {
                                (!fallback_refusal(&failure.original)).then_some(failure.original)
                            }),
                            ..original
                        };
                        routing = None;
                    }
                    let canceled = abort.is_cancelled()
                        || output
                            .client_tx
                            .as_ref()
                            .or(output.tx.as_ref())
                            .is_some_and(|tx| tx.is_closed())
                        || srv
                            .store
                            .cancel_requested(&routed.task)
                            .await
                            .unwrap_or(true);
                    // Cleanup can drain late tool/permission activity from this provider.
                    observation
                        .as_ref()
                        .unwrap()
                        .0
                        .retain_replay_effects(&mut failure);
                    let mut next_entry = None;
                    let transition = routing.take().ok_or(failure.clone()).and_then(|run| {
                        output.transition(run, failure.clone(), canceled, |next| {
                            let overrides = AgentOverride {
                                model: Some(next.model.clone()),
                                ..routed.overrides.clone().unwrap_or_default()
                            };
                            next_entry = srv.coordinator().admit_served_candidate_with_billing(
                                next,
                                &overrides,
                                routed.session_cwd.as_ref(),
                            );
                            next_entry.as_ref().map(|_| next.clone()).ok_or(
                                BridgeError::ConfigMismatch {
                                    field: "fallback authority",
                                },
                            )
                        })
                    });
                    match transition {
                        Ok((run, next)) => {
                            let mut bindings = srv.bindings().lock().await;
                            if bindings
                                .get(&routed.task)
                                .is_some_and(|b| b.session == dispatch.session)
                            {
                                bindings.remove(&routed.task);
                            }
                            drop(bindings);
                            admitted_entry = next_entry;
                            candidate_agent = next.agent;
                            routed.overrides.get_or_insert_with(Default::default).model =
                                Some(next.model);
                            preceding = Some(failure);
                            routing = Some(run);
                            continue;
                        }
                        Err(failure) => collected = vec![Err(failure)],
                    }
                }
            }
            break collected;
        },
        RouteTarget::Delegate => {
            if let Some(history) = direct_history.as_mut() {
                if let Err(error) = history.mark_prompt_dispatch().await {
                    if let Err(terminal_error) = history
                        .finish("failed", "prompt_barrier_failed", true, "not_needed")
                        .await
                    {
                        tracing::warn!(error = ?terminal_error, "delegate prompt barrier finalization failed");
                    }
                    return identity_refusal_response(id, &error, &params);
                }
            }
            match srv
                .delegation
                .delegate(&routed.auth, &routed.task, routed.parts)
                .await
            {
                Ok(delegated) => {
                    let mut peer_watch = delegated.peer_task;
                    // Drain the events first: the real client captures the peer id
                    // lazily as frames are consumed, so the watch only becomes
                    // Some(peer) AFTER the stream has been driven. Reading it before
                    // collect (the old behavior) saw None and never persisted the
                    // mapping, leaving the unary-delegated task un-cancellable.
                    let collected: Vec<Result<Event, BridgeError>> =
                        delegated.events.collect().await;

                    // Now persist local->peer. Clone the value out and drop the
                    // (non-Send) watch ref before awaiting.
                    let peer = peer_watch.borrow_and_update().clone();
                    if let Some(peer) = peer {
                        let _ = srv.store.set_peer_task(&routed.task, &peer).await;
                        // Latch-apply: if an inbound CancelTask already requested a
                        // cancel for this task, honor it now — respecting the
                        // single-cancel guard so we don't double-POST.
                        if srv
                            .store
                            .cancel_requested(&routed.task)
                            .await
                            .unwrap_or(false)
                            && try_win_peer_cancel(&srv.cancelled_peers, &routed.task).await
                        {
                            let _ = srv.delegation.cancel(&peer).await;
                        }
                    }
                    collected
                        .into_iter()
                        .map(|event| event.map_err(Into::into))
                        .collect()
                }
                Err(e) => vec![Err(e.into())],
            }
        }
        // Fanout handled above; this arm is unreachable.
        RouteTarget::Fanout => unreachable!("fanout handled by unary_fanout_message"),
        // Detached submit: mint a unique id, persist Working, register the
        // cancel token, spawn the runner, and return a working Task NOW.
        RouteTarget::Workflow(ref wf_id) => {
            // #10 slice 4/7: delegate the detached submit to the Coordinator (always
            // present now). STRIP agent/model/effort/mode — the A2A Workflow arm has
            // ALWAYS dropped them (AgentOverride is dropped for workflows) and
            // `run_workflow` REJECTS them (inv 7 / Fable M1): forwarding them would turn
            // a today-succeeding `a2a-bridge.model` submit into InvalidRequest. The
            // Coordinator submits over the SAME shared task_store / progress_hubs /
            // workflow_cancels / executor and encodes the spec via the SAME
            // `encode_workflow_spec` (s8 T9), so the durable record + runner + cancel
            // token are identical. cwd was already validated in `gate()` against the
            // adapter's real root; the Coordinator's re-validation (root None) is a
            // no-op re-parse.
            let input: String = routed
                .parts
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let op = bridge_coordinator::params::OpParams {
                workflow: Some(wf_id.as_str().to_string()),
                skill: None,
                input,
                context: None,
                fork_from: None,
                handoff_from: None,
                agent: None,
                model: None,
                effort: None,
                mode: None,
                cwd: routed.session_cwd.as_ref().map(|c| c.as_str().to_string()),
            };
            return match srv
                .coordinator()
                .run_workflow_with_identity(op, supplied_identity)
                .await
            {
                Ok(locator) => {
                    let identity = bridge_core::ids::AttemptIdentity {
                        execution_id: locator.execution_id.clone(),
                        attempt_id: locator.attempt_id.clone(),
                        ordinal: locator.attempt_ordinal,
                        parent_attempt_id: locator.parent_attempt_id.clone(),
                    };
                    let working = a2a::Task {
                        id: locator.task_id.as_str().to_owned(),
                        context_id: locator.execution_id.as_str().to_owned(),
                        status: a2a::TaskStatus {
                            state: a2a::TaskState::Working,
                            message: None,
                            timestamp: None,
                        },
                        artifacts: None,
                        history: None,
                        metadata: Some(attempt_identity_metadata(
                            &identity,
                            locator.telemetry_unavailable,
                        )),
                    };
                    jsonrpc_ok(id, json!({ "task": working, "locator": locator }))
                }
                Err(e) => output.error(id, &e).await,
            };
        }
    };

    if output.unary_leg {
        for event in collected {
            match event {
                Ok(event) if event.kind() == &EventKind::Terminal => {
                    if event.outcome() != Some(TaskOutcome::Completed) {
                        let _ = output
                            .tx
                            .as_ref()
                            .unwrap()
                            .send(Err(BridgeError::SessionExpired))
                            .await;
                    }
                }
                event => {
                    let _ = output
                        .tx
                        .as_ref()
                        .unwrap()
                        .send(event.map_err(|e| e.surfaced_error()))
                        .await;
                }
            }
        }
        if provider_resolution.is_some_and(|r| r.outcome.as_str() != "completed") {
            let _ = output
                .tx
                .as_ref()
                .unwrap()
                .send(Err(BridgeError::MissingTerminal))
                .await;
        }
        return jsonrpc_ok(id, Value::Null);
    }

    // Surface a terminal error if the pipeline failed/suspended.
    if let Some(Err(e)) = collected.iter().find(|r| r.is_err()) {
        let reason = if matches!(e.original, BridgeError::MissingTerminal) {
            "protocol_missing_terminal"
        } else {
            "prompt_failed"
        };
        if let Some(history) = direct_history.as_mut() {
            history.seal_child_liveness(child_liveness);
            let durable = match detached_cleanup.take() {
                Some(cleanup) => {
                    history
                        .finish_with_detached_cleanup("failed", reason, true, cleanup)
                        .await
                }
                None => {
                    history
                        .finish("failed", reason, true, cleanup_disposition)
                        .await
                }
            };
            // The ledger is the accepted-work authority. If it cannot publish
            // terminal truth, that failure wins over the transient backend cause.
            if let Err(terminal_error) = durable {
                let mut original = e.surfaced_error();
                if let BridgeError::BudgetRefused { refusal } = &mut original {
                    refusal.persistence = Some(Box::new(terminal_error));
                    return output.error(id, &original).await;
                }
                return output.error(id, &terminal_error).await;
            }
        }
        return output.error(id, &e.surfaced_error()).await;
    }
    let events: Vec<Event> = collected.into_iter().filter_map(|r| r.ok()).collect();
    // Local unary responses intentionally keep BOTH the `status` chunks and
    // `artifact.text` (large outputs can appear twice on the wire today).
    // `artifact.text` prefers the translator's Artifact text and only falls back
    // to the joined Status text for local no-Artifact/no-Done streams;
    // non-local routes retain the existing empty-string fallback when no
    // Artifact exists.
    let status_chunks: Vec<&str> = events
        .iter()
        .filter(|e| e.kind() == &EventKind::Status)
        .map(|e| e.text())
        .collect();
    let artifact_text = events
        .iter()
        .rev()
        .find(|e| e.kind() == &EventKind::Artifact)
        .map(|e| e.text().to_string())
        .unwrap_or_else(|| {
            if route_was_local {
                status_chunks.join("")
            } else {
                String::new()
            }
        });

    // The terminal state is Completed unless the translator emitted a terminal
    // outcome (a cancelled local turn -> Canceled); a backend error is handled
    // above as a JSON-RPC error.
    let mut state = match events.iter().rev().find_map(|e| e.outcome()) {
        Some(TaskOutcome::Canceled) => "TASK_STATE_CANCELED",
        Some(TaskOutcome::Failed) => "TASK_STATE_FAILED",
        _ => "TASK_STATE_COMPLETED",
    };

    if let Some(history) = direct_history.as_mut() {
        history.seal_child_liveness(child_liveness);
        let (outcome, reason, degraded) = match state {
            "TASK_STATE_COMPLETED" => ("completed", "completed", false),
            "TASK_STATE_CANCELED" => ("canceled", "canceled", true),
            _ => ("failed", "prompt_failed", true),
        };
        if let Some(resolved) = provider_resolution {
            history.retain_provider_resolution(resolved);
        }
        let (outcome, reason, degraded) =
            provider_resolution.map_or((outcome, reason, degraded), |resolved| {
                (
                    resolved.outcome.as_str(),
                    resolved.reason.as_str(),
                    degraded || resolved.outcome.as_str() != "completed",
                )
            });
        let terminal = match history
            .finish_resolved(outcome, reason, degraded, cleanup_disposition)
            .await
        {
            Ok(terminal) => terminal,
            Err(error) => return output.error(id, &error).await,
        };
        state = match terminal.outcome.as_str() {
            "completed" => "TASK_STATE_COMPLETED",
            "canceled" => "TASK_STATE_CANCELED",
            _ => "TASK_STATE_FAILED",
        };
    }

    output
        .terminal(match state {
            "TASK_STATE_CANCELED" => TaskOutcome::Canceled,
            "TASK_STATE_FAILED" => TaskOutcome::Failed,
            _ => TaskOutcome::Completed,
        })
        .await;
    let metadata = attempt_identity_metadata(&supplied_identity, None);
    let mut result = json!({
        "task": {
            "id": routed.task.as_str(),
            "state": state,
            "metadata": metadata,
        },
        "artifact": { "text": artifact_text },
        "status": status_chunks,
    });
    // A forked turn names the context it started, which the caller may not have chosen.
    if let (Some(_), Some(ctx)) = (
        routed.fork_from.as_ref().or(routed.handoff_from.as_ref()),
        &routed.context_id,
    ) {
        result["task"]["contextId"] = json!(ctx.as_str());
    }
    jsonrpc_ok(id, result)
}

/// Unary fan-out path: run both sources concurrently via `fanout::run`, collect
/// all events, then build an `a2a::Task` response with one `Artifact` per source.
async fn unary_fanout_message(
    srv: Arc<InboundServer>,
    id: Value,
    routed: RoutedCall,
    identity: bridge_core::ids::AttemptIdentity,
    mut direct_history: Option<bridge_coordinator::DirectAttemptHandle>,
) -> Response {
    let agent = local_agent_id(&srv, &routed.target);
    if routed.context_id.is_none()
        && !srv.bindings().lock().await.contains_key(&routed.task)
        && matches!(srv.store.session_for(&routed.task).await, Ok(None))
    {
        if let Some(routing) = srv.coordinator().freeze_direct_fallback(
            &agent,
            &routed.overrides.clone().unwrap_or_default(),
            routed.session_cwd.as_ref(),
        ) {
            return fallback_fanout(srv, id, routed, identity, direct_history, routing, None).await;
        }
    }
    let _ = srv.store.put(&routed.task, &routed.session).await;
    // Mark the task as fanout so Task 6 (cancel_task) can distinguish it.
    let _ = srv.store.set_fanout(&routed.task).await;

    let agent_id = local_agent_id(&srv, &routed.target);
    let diagnostic = direct_diagnostic_observer();

    // Mint the local leg's turn identity and evidence binding before any
    // session effect so an identity/entropy refusal stays a pre-effect
    // refusal instead of leaving a configured session behind.
    let local_leg = match direct_history.as_ref() {
        Some(history) => {
            let turn_id = match mint_turn_id() {
                Ok(turn_id) => turn_id,
                Err(error) => return bridge_err_to_jsonrpc(id, &error),
            };
            // Fan-out has no session-manager generation; the binding helper
            // advances the bridge-minted floor to a valid generation.
            match history.multi_provider_leg_binding(0, &routed.session, &turn_id) {
                Ok(binding) => Some((turn_id, binding)),
                Err(error) => return bridge_err_to_jsonrpc(id, &error),
            }
        }
        None => None,
    };

    // Resolve the local agent ONCE, apply its effective config, and HOLD its lease
    // (`_lease`) for the unary collect's lifetime so the slot can't retire mid-run.
    // A resolve/configure failure makes the local source a single labeled error frame.
    let mut resolved = resolve_for_fanout(
        &srv,
        &agent_id,
        identity.clone(),
        &routed.session,
        routed.overrides.as_ref(),
        routed.session_cwd.clone(),
        diagnostic.clone(),
    )
    .await;
    let kiro_backend = resolved
        .as_ref()
        .ok()
        .map(|(backend, _, _)| backend.clone());

    // Both sources are still lazy here. Persist the acceptance boundary before
    // opening delegation or polling the local provider source.
    if let Some(history) = direct_history.as_mut() {
        if let Err(error) = history.mark_prompt_dispatch().await {
            let usage = resolved
                .as_mut()
                .ok()
                .and_then(|(_, _, usage)| usage.take());
            let error = bridge_core::translator::AccountingFailureV1::from(error)
                .settle(usage)
                .await;
            // Resolution has already configured the local session even though no
            // provider prompt was polled. Release that exact backend before
            // recording the terminal cleanup disposition. Cleanup/finalization
            // failures are diagnostic only here: the prompt-barrier error remains
            // the bounded error returned to the caller.
            let cleanup_disposition = match kiro_backend.as_ref() {
                Some(backend) => match backend.release_session_checked(&routed.session).await {
                    Ok(disposition) => disposition.as_str(),
                    Err(cleanup_error) => {
                        tracing::warn!(error = ?cleanup_error, "fanout prompt barrier cleanup failed");
                        "failed"
                    }
                },
                None => "not_needed",
            };
            if let Err(terminal_error) = history
                .finish("failed", "prompt_barrier_failed", true, cleanup_disposition)
                .await
            {
                tracing::warn!(error = ?terminal_error, "fanout prompt barrier finalization failed");
            }
            return bridge_err_to_jsonrpc(id, &error.surfaced_error());
        }
        // Every provider leg registered from here on belongs to one bounded
        // multi-provider terminal projection: exact producer/final evidence
        // projects only when exactly one leg is reached.
        history.begin_multi_provider_terminal();
    }

    let (kiro_source, _lease) = match resolved {
        Ok((backend, lease, usage)) => {
            let (leg_turn, leg_recorder, leg_evidence) = match (direct_history.as_ref(), local_leg)
            {
                (Some(history), Some((turn_id, binding))) => {
                    let (recorder, evidence) = history
                        .multi_provider_leg(backend.terminal_evidence_capability(), Some(binding));
                    (Some(turn_id), recorder, evidence)
                }
                _ => (
                    None,
                    Arc::new(bridge_core::attempt_activity::NoopAttemptRecorder)
                        as Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
                    Arc::new(bridge_core::terminal_evidence::SharedTurnEvidence::unsupported())
                        as Arc<dyn bridge_core::terminal_evidence::TerminalEvidenceSink>,
                ),
            };
            let src = local_kiro_source(
                srv.local_source_label.clone(),
                backend.clone(),
                usage,
                srv.store.clone(),
                srv.policy().clone(),
                routed.task.clone(),
                routed.session.clone(),
                routed.parts.clone(),
                diagnostic,
                leg_turn,
                leg_recorder,
                leg_evidence,
                // Unary fan-out honours `client_watching` as unary `message/send` does: dropping
                // this request future drops `rx`, so `fanout::run` returns on `tx.closed()` and
                // drops this leg's stream, and the ACP driver cancels a dropped prompt.
                served_turn_liveness(&routed, true),
            );
            (src, Some(lease))
        }
        Err(e) => (
            Source::failed(&srv.local_source_label, e.surfaced_error()),
            None,
        ),
    };

    // Build the peer source by opening delegation.
    let peer_delegation = match direct_history.as_ref() {
        Some(history) => {
            let dispatched = history.multi_provider_leg_dispatch_observer(
                bridge_core::terminal_evidence::EvidenceCapability::Unsupported,
                None,
            );
            srv.delegation
                .delegate_observed(&routed.auth, &routed.task, routed.parts, dispatched)
                .await
        }
        None => {
            srv.delegation
                .delegate(&routed.auth, &routed.task, routed.parts)
                .await
        }
    };
    let peer_source = match peer_delegation {
        Ok(d) => Source::from_stream("peer", d.events),
        Err(e) => Source::failed("peer", e),
    };

    // Drain all fanout events synchronously via an mpsc channel.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Event, BridgeError>>(64);
    let run_handle = tokio::spawn(async move {
        fanout::run(vec![kiro_source, peer_source], tx).await;
    });

    let mut all_events: Vec<Event> = Vec::new();
    let mut terminal_outcome = TaskOutcome::Completed;
    while let Some(item) = rx.recv().await {
        match item {
            Ok(ev) => {
                if ev.kind() == &EventKind::Terminal {
                    if let Some(o) = ev.outcome() {
                        terminal_outcome = o;
                    }
                } else {
                    all_events.push(ev);
                }
            }
            Err(e) => {
                if let Some(history) = direct_history.as_mut() {
                    if let Err(terminal_error) = history
                        .finish("failed", "prompt_failed", true, "unknown")
                        .await
                    {
                        tracing::warn!(error = ?terminal_error, "A2A fanout finalization failed after prompt error");
                    }
                }
                return bridge_err_to_jsonrpc(id, &e);
            }
        }
    }
    let _ = run_handle.await;

    render_unary_fanout(
        id,
        &routed.task,
        &identity,
        direct_history.as_mut(),
        all_events,
        terminal_outcome,
    )
    .await
}

async fn fallback_fanout(
    srv: Arc<InboundServer>,
    id: Value,
    mut routed: RoutedCall,
    identity: bridge_core::ids::AttemptIdentity,
    mut history: Option<bridge_coordinator::DirectAttemptHandle>,
    routing: bridge_core::fallback_runtime::FrozenFallbackInvocationV1,
    stream_tx: Option<tokio::sync::mpsc::Sender<Result<Event, BridgeError>>>,
) -> Response {
    let _ = srv.store.set_fanout(&routed.task).await;
    let control = Arc::new(bridge_coordinator::dispatch::ColdAbortControl::new(
        Default::default(),
    ));
    let _fallback_cancel = ServedFallbackCancel::register(&srv, &routed.task, &control);
    let peer_control = control.clone();
    // Acceptance is shared by both legs; the peer observer only counts provider reach.
    if let Some(history) = history.as_mut() {
        if let Err(error) = history.mark_prompt_dispatch().await {
            if let Err(terminal_error) = history
                .finish("failed", "prompt_barrier_failed", true, "not_needed")
                .await
            {
                tracing::warn!(error = ?terminal_error, "fanout prompt barrier finalization failed");
            }
            if let Some(tx) = &stream_tx {
                let _ = tx.send(Err(error.clone())).await;
                let _ = tx.send(Ok(Event::terminal(TaskOutcome::Failed))).await;
            }
            return bridge_err_to_jsonrpc(id, &error);
        }
    }
    let task = routed.task.clone();
    let peer_srv = srv.clone();
    let peer_task = task.clone();
    let auth = routed.auth.clone();
    let parts = routed.parts.clone();
    let dispatched = history.as_mut().map(|h| {
        h.begin_multi_provider_terminal();
        h.multi_provider_leg_dispatch_observer(
            bridge_core::terminal_evidence::EvidenceCapability::Unsupported,
            None,
        )
    });
    let delegate_srv = srv.clone();
    let delegate_task = task.clone();
    let mut delegation = Box::pin(async move {
        match dispatched {
            Some(observer) => {
                delegate_srv
                    .delegation
                    .delegate_observed(&auth, &delegate_task, parts, observer)
                    .await
            }
            None => {
                delegate_srv
                    .delegation
                    .delegate(&auth, &delegate_task, parts)
                    .await
            }
        }
    });
    // Serialize the first peer poll with CancelTask's acknowledgement, before
    // starting the local driver: its synchronous poll guard uses this same lock.
    // Pending delegation then progresses concurrently without holding the lock.
    let permit = peer_control.first_poll.lock().await;
    let first = if peer_control.token.is_cancelled()
        || stream_tx.as_ref().is_some_and(|tx| tx.is_closed())
        || peer_srv
            .store
            .cancel_requested(&peer_task)
            .await
            .unwrap_or(true)
    {
        None
    } else {
        Some(
            futures::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(delegation.as_mut(), cx))
            })
            .await,
        )
    };
    drop(permit);
    let peer = Source::from_stream(
        "peer",
        Box::pin(async_stream::stream! {
            let Some(first) = first else { return; };
            let delegated = match first {
                std::task::Poll::Ready(result) => result,
                std::task::Poll::Pending => delegation.await,
            };
            match delegated {
                Ok(d) => {
                    // Use the same fan-out key as CancelTask, including late peer discovery.
                    let mut watch = d.peer_task;
                    let mut events = d.events;
                    loop {
                        let current = watch.borrow_and_update().clone();
                        if let Some(peer) = current.clone() {
                            let _ = peer_srv.store.set_peer_task(&peer_task, &peer).await;
                            if peer_srv.store.cancel_requested(&peer_task).await.unwrap_or(false)
                                && try_win_cancel_key(&peer_srv.cancelled_peers, format!("{}:peer", peer_task.as_str())).await {
                                let _ = peer_srv.delegation.cancel(&peer).await;
                            }
                        }
                        tokio::select! {
                            item = events.next() => match item {
                            Some(item) => {
                                if item.is_err() { try_win_cancel_key(&peer_srv.cancelled_peers, format!("{}:peer", peer_task.as_str())).await; }
                                yield item;
                            }
                            None => break,
                        },
                            changed = watch.changed(), if watch.has_changed().is_ok() => { let _ = changed; },
                        _ = poll_cancel_requested(peer_srv.store.as_ref(), &peer_task), if current.is_some() => {
                            if try_win_cancel_key(&peer_srv.cancelled_peers, format!("{}:peer", peer_task.as_str())).await {
                                let _ = peer_srv.delegation.cancel(current.as_ref().unwrap()).await;
                            }
                            break;
                        },
                        }
                    }
                }
                Err(e) => yield Err(e),
            }
            try_win_cancel_key(&peer_srv.cancelled_peers, format!("{}:peer", peer_task.as_str())).await;
        }),
    );
    let (local_tx, mut local_rx) = tokio::sync::mpsc::channel::<Result<Event, BridgeError>>(64);
    let local_srv = srv.clone();
    let local_task = task.clone();
    let local = Source::from_stream(
        srv.local_source_label.clone(),
        Box::pin(async_stream::stream! {
            while let Some(event) = local_rx.recv().await {
                if event.is_err() {
                    try_win_cancel_key(&local_srv.cancelled_peers, format!("{}:kiro", local_task.as_str())).await;
                }
                yield event;
            }
            try_win_cancel_key(&local_srv.cancelled_peers, format!("{}:kiro", local_task.as_str())).await;
        }),
    );
    routed.target = RouteTarget::Local(routing.source().agent.clone());
    let (_, _, (events, mut outcome)) = {
        let driver = run_admitted_message(
            srv.clone(),
            Value::Null,
            Value::Null,
            routed,
            identity.clone(),
            &mut history,
            ServedEventOutput {
                tx: Some(local_tx),
                routing: Some(routing),
                unary_leg: true,
                fallback_control: Some(control),
                streaming_leg: stream_tx.is_some(),
                client_tx: stream_tx.clone(),
                exposed: false,
            },
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let merge = fanout::run(vec![local, peer], tx);
        let collect = async {
            let mut events = Vec::new();
            let mut outcome = TaskOutcome::Failed;
            while let Some(Ok(event)) = rx.recv().await {
                if let Some(terminal) = event.outcome() {
                    outcome = terminal;
                } else if let Some(tx) = &stream_tx {
                    let _ = tx.send(Ok(event)).await;
                } else {
                    events.push(event);
                }
            }
            (events, outcome)
        };
        let work = async { tokio::join!(driver, merge, collect) };
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = async { stream_tx.as_ref().unwrap().closed().await }, if stream_tx.is_some() => {
                // Disconnect and CancelTask share active-candidate ownership and peer
                // deduplication, including pending delegation and late ID discovery.
                // Keep polling the driver: it may own the FIFO bindings-mutex
                // reservation ahead of cancellation's acquisition.
                let (_, result) = tokio::join!(
                    cancel_admitted_task(srv.clone(), Value::Null, task.clone()),
                    &mut work,
                );
                result
            }
            result = &mut work => result,
        }
    };
    // The collector can finish while disconnect cancellation waits for bindings.
    // Resolve the latch after both futures finish, before publishing the terminal.
    if srv.store.cancel_requested(&task).await.unwrap_or(false) {
        outcome = TaskOutcome::Canceled;
    }
    if let Some(tx) = stream_tx {
        if let Some(history) = history.as_mut() {
            let (state, reason) = match outcome {
                TaskOutcome::Completed => ("completed", "completed"),
                TaskOutcome::Canceled => ("canceled", "canceled"),
                _ => ("failed", "prompt_failed"),
            };
            match history
                .finish_resolved(state, reason, state != "completed", "unknown")
                .await
            {
                Ok(terminal) => {
                    outcome = match terminal.outcome.as_str() {
                        "completed" => TaskOutcome::Completed,
                        "canceled" => TaskOutcome::Canceled,
                        _ => TaskOutcome::Failed,
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    outcome = TaskOutcome::Failed;
                }
            }
        }
        let _ = tx.send(Ok(Event::terminal(outcome))).await;
        return jsonrpc_ok(id, Value::Null);
    }
    render_unary_fanout(id, &task, &identity, history.as_mut(), events, outcome).await
}

async fn render_unary_fanout(
    id: Value,
    task_id: &TaskId,
    identity: &bridge_core::ids::AttemptIdentity,
    direct_history: Option<&mut bridge_coordinator::DirectAttemptHandle>,
    all_events: Vec<Event>,
    terminal_outcome: TaskOutcome,
) -> Response {
    // Build one a2a::Artifact per source from the collected artifact events.
    let artifacts: Vec<a2a::Artifact> = all_events
        .iter()
        .filter(|e| e.kind() == &EventKind::Artifact)
        .map(|e| {
            let name = e.source().map(|s| s.to_owned());
            a2a::Artifact {
                artifact_id: a2a::new_artifact_id(),
                name,
                description: None,
                parts: vec![a2a::Part::text(e.text())],
                metadata: None,
                extensions: None,
            }
        })
        .collect();

    let mut state = match terminal_outcome {
        TaskOutcome::Completed => a2a::TaskState::Completed,
        TaskOutcome::Failed => a2a::TaskState::Failed,
        TaskOutcome::Canceled => a2a::TaskState::Canceled,
    };

    if let Some(history) = direct_history {
        let (outcome, reason, degraded) = match terminal_outcome {
            TaskOutcome::Completed => ("completed", "completed", false),
            TaskOutcome::Failed => ("failed", "prompt_failed", true),
            TaskOutcome::Canceled => ("canceled", "canceled", true),
        };
        // The durable resolved terminal is authoritative for the public
        // state: a single reached v1 leg's evidence resolution must not
        // diverge from the wire response. Multi-leg and unsupported attempts
        // pass their stream outcome through unchanged.
        match history
            .finish_resolved(outcome, reason, degraded, "unknown")
            .await
        {
            Ok(terminal) => {
                state = match terminal.outcome.as_str() {
                    "completed" => a2a::TaskState::Completed,
                    "canceled" => a2a::TaskState::Canceled,
                    _ => a2a::TaskState::Failed,
                };
            }
            Err(error) => return bridge_err_to_jsonrpc(id, &error),
        }
    }

    let task = a2a::Task {
        id: task_id.as_str().to_owned(),
        context_id: task_id.as_str().to_owned(),
        status: a2a::TaskStatus {
            state,
            message: None,
            timestamp: None,
        },
        artifacts: if artifacts.is_empty() {
            None
        } else {
            Some(artifacts)
        },
        history: None,
        metadata: Some(attempt_identity_metadata(identity, None)),
    };

    jsonrpc_ok(
        id,
        serde_json::to_value(&task).expect("a2a::Task serializes"),
    )
}

/// `CancelTask` -> propagate cancel to the backend for the task's session.
async fn cancel_task(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    // Cancel is still gated (auth + version) but does not run the translator.
    let token = bearer_token(&headers);
    let inbound = match token {
        Some(t) => InboundRequest::with_token(&t),
        None => InboundRequest::anon(),
    };
    if let Err(e) = srv.auth.authorize(&inbound) {
        return bridge_err_to_jsonrpc(id, &e);
    }

    let task = match task_id_from_params(&params) {
        Ok(t) => t,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };

    cancel_admitted_task(srv, id, task).await
}

async fn cancel_admitted_task(srv: Arc<InboundServer>, id: Value, task: TaskId) -> Response {
    // Snapshot before store awaits. A late cancel cannot follow a reused task id
    // to a different operation.
    let warm = srv.warm_tasks.target(&task);
    let control = srv
        .bindings()
        .lock()
        .await
        .get(&task)
        .and_then(|binding| binding.abort.clone())
        .or_else(|| srv.fallback_cancels.lock().unwrap().get(&task).cloned());
    let cancel_permit = match &control {
        Some(control) => Some(control.first_poll.clone().lock_owned().await),
        None => None,
    };
    // Always latch the early-cancel flag: this covers the race where the peer id
    // is not yet known (the streaming supervisor's select! / peer-persist watcher
    // will apply the cancel once the id appears) and signals an in-flight stream.
    let _ = srv.store.request_cancel(&task).await;
    if let Some(control) = control {
        control.token.cancel();
    }
    drop(cancel_permit);

    // Durable detached task? Consult the store first (it owns the truth).
    if let Ok(Some(rec)) = srv.task_store().get(&task).await {
        use bridge_core::task_store::TaskRecordStatus;
        if rec.status.is_terminal() {
            // Already finished — return its true state; do NOT re-cancel / touch a backend.
            let wire = match rec.status {
                TaskRecordStatus::Completed => "TASK_STATE_COMPLETED",
                TaskRecordStatus::Canceled => "TASK_STATE_CANCELED",
                _ => "TASK_STATE_FAILED", // Failed | Interrupted
            };
            return jsonrpc_ok(
                id,
                json!({ "task": { "id": task.as_str(), "state": wire } }),
            );
        }
        // Working: fire the token if a live runner owns it (the runner observes the
        // token and writes Canceled). Scope the guard so it is NOT held across an await.
        let fired = {
            let guard = srv.workflow_cancels().lock().await;
            match guard.get(&task) {
                Some(tok) => {
                    tok.cancel();
                    true
                }
                None => false,
            }
        };
        if fired {
            return jsonrpc_ok(
                id,
                json!({ "task": { "id": task.as_str(), "state": "TASK_STATE_CANCELED" } }),
            );
        }
        // No live token. The runner removes its token only AFTER writing the terminal
        // row, so "no token" usually means it already finished — flip ONLY if still
        // Working (atomic guard against clobbering that just-written terminal).
        let flipped = srv
            .task_store()
            .cancel_if_working(&task, crate::workflow_sink::now_ms())
            .await
            .unwrap_or(false);
        if flipped {
            return jsonrpc_ok(
                id,
                json!({ "task": { "id": task.as_str(), "state": "TASK_STATE_CANCELED" } }),
            );
        }
        // The runner finished between our read and here — report its true terminal state.
        if let Ok(Some(rec2)) = srv.task_store().get(&task).await {
            let wire = match rec2.status {
                TaskRecordStatus::Completed => "TASK_STATE_COMPLETED",
                TaskRecordStatus::Canceled => "TASK_STATE_CANCELED",
                _ => "TASK_STATE_FAILED",
            };
            return jsonrpc_ok(
                id,
                json!({ "task": { "id": task.as_str(), "state": wire } }),
            );
        }
        return jsonrpc_ok(
            id,
            json!({ "task": { "id": task.as_str(), "state": "TASK_STATE_CANCELED" } }),
        );
    }

    // Workflow cancel: if this task is an in-flight workflow run, cancel its token
    // (the producer's executor stream observes the token and ends Canceled) and
    // return the same CANCELED response the other cancel arms return. Checked
    // before the is_fanout branch — a workflow task is neither fan-out nor delegate.
    if let Some(tok) = srv.workflow_cancels().lock().await.get(&task) {
        tok.cancel();
        return jsonrpc_ok(
            id,
            json!({ "task": { "id": task.as_str(), "state": "TASK_STATE_CANCELED" } }),
        );
    }

    // Decide cancel-both (fan-out) vs peer-only (plain delegate) vs local-only.
    // Cx1: a fan-out task has BOTH a Kiro session AND a peer, so the peer-only
    // branch (used for plain delegate) would LOSE the Kiro cancel — branch on
    // is_fanout to cancel both, each guarded by its per-source key.
    if let Some(target) = warm {
        if let Err(error) = target.cancel(srv.session_manager()).await {
            return bridge_err_to_jsonrpc(id, &error);
        }
        return jsonrpc_ok(
            id,
            json!({ "task": { "id": task.as_str(), "state": "TASK_STATE_CANCELED" } }),
        );
    }

    if srv.store.is_fanout(&task).await.unwrap_or(false) {
        // Fan-out: cancel the Kiro session immediately by its known id (never
        // awaiting the peer), AND the peer (latched if not yet known). The
        // supervisor (if still alive) races on the same per-source keys, so each
        // source is cancelled exactly once across both paths.
        let session = match srv.store.session_for(&task).await {
            Ok(Some(s)) => s,
            _ => SessionId::parse(format!("session-{}", task.as_str()))
                .unwrap_or_else(|_| SessionId::parse("session-default").unwrap()),
        };
        // Attempt BOTH cancels regardless of either's result so a failing Kiro
        // cancel never orphans the peer's upstream task (and vice-versa). Each is
        // still guarded by its per-source key, so exactly-once holds across this
        // path and the supervisor. We collect the first error (if any) and return
        // it only AFTER both cancels have been attempted.
        let mut first_err: Option<BridgeError> = None;
        let resolving_fallback = srv.fallback_cancels.lock().unwrap().contains_key(&task)
            && !srv.bindings().lock().await.contains_key(&task)
            && !srv.pending_cold.lock().unwrap().contains_key(&task);
        if !resolving_fallback
            && try_win_cancel_key(&srv.cancelled_peers, format!("{}:kiro", task.as_str())).await
        {
            // Prefer the task's bound instance; fall back to the default agent if no
            // binding exists yet (binding-or-fallback; T11 makes this binding-only).
            match cancel_backend_for(&srv, &task).await {
                Ok((backend, _lease, bound_session)) => {
                    if let Err(e) = backend
                        .cancel(bound_session.as_ref().unwrap_or(&session))
                        .await
                    {
                        first_err.get_or_insert(e);
                    }
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if let Ok(Some(peer)) = srv.store.peer_task_for(&task).await {
            if try_win_cancel_key(&srv.cancelled_peers, format!("{}:peer", task.as_str())).await {
                if let Err(e) = srv.delegation.cancel(&peer).await {
                    first_err.get_or_insert(e);
                }
            }
        }
        // If the peer id is not yet known, the request_cancel latch (set above)
        // plus the supervisor's peer-watch applier cancel it once it appears.
        if let Some(e) = first_err {
            return bridge_err_to_jsonrpc(id, &e);
        }
    } else {
        // S2b: if the task is delegated, cancel the peer directly. This path covers
        // the case where the stream/supervisor has already ended; the single-cancel
        // guard ensures we don't double-POST when the supervisor is still alive and
        // its poll_cancel_requested arm (woken by the request_cancel latch above)
        // would otherwise cancel the same peer.
        match srv.store.peer_task_for(&task).await {
            Ok(Some(peer)) => {
                if try_win_peer_cancel(&srv.cancelled_peers, &task).await {
                    if let Err(e) = srv.delegation.cancel(&peer).await {
                        return bridge_err_to_jsonrpc(id, &e);
                    }
                }
            }
            _ => {
                // Local task: cancel the backend for the task's session. Prefer the
                // task's bound instance; fall back to the default agent if no binding
                // exists yet (binding-or-fallback; T11 makes this binding-only).
                let session = match srv.store.session_for(&task).await {
                    Ok(Some(s)) => s,
                    _ => SessionId::parse(format!("session-{}", task.as_str()))
                        .unwrap_or_else(|_| SessionId::parse("session-default").unwrap()),
                };
                // `_lease` keeps the backend leased until its cancel completes.
                let (backend, _lease, bound_session) = match cancel_backend_for(&srv, &task).await {
                    Ok(target) => target,
                    Err(e) => return bridge_err_to_jsonrpc(id, &e),
                };
                if let Err(e) = backend
                    .cancel(bound_session.as_ref().unwrap_or(&session))
                    .await
                {
                    return bridge_err_to_jsonrpc(id, &e);
                }
            }
        }
    }
    jsonrpc_ok(
        id,
        json!({ "task": { "id": task.as_str(), "state": "TASK_STATE_CANCELED" } }),
    )
}

fn served_parts(
    handoff: bool,
    seed: Option<&str>,
    injects: &[bridge_core::domain::QueuedInject],
    base: Vec<Part>,
) -> Vec<Part> {
    if !handoff {
        return assemble_turn_parts(seed, injects, base);
    }
    let mut parts = assemble_turn_parts(None, injects, base);
    if let Some(text) = seed {
        parts.insert(
            0,
            Part {
                text: text.to_owned(),
            },
        );
    }
    parts
}

fn authorize_headers(srv: &InboundServer, headers: &HeaderMap) -> Result<(), BridgeError> {
    authenticate_headers(srv, headers).map(|_| ())
}
fn authenticate_headers(
    srv: &InboundServer,
    headers: &HeaderMap,
) -> Result<AuthContext, BridgeError> {
    let inbound = match bearer_token(headers) {
        Some(t) => InboundRequest::with_token(&t),
        None => InboundRequest::anon(),
    };
    srv.auth.authorize(&inbound)
}

fn context_id_arg(params: &Value) -> Result<ContextId, BridgeError> {
    params
        .get("contextId")
        .and_then(|v| v.as_str())
        .ok_or(BridgeError::InvalidRequest { field: "contextId" })
        .and_then(ContextId::parse)
}

async fn attempt_status_rpc(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    // Authorization deliberately precedes locator parsing so malformed or
    // unknown attempt identifiers are not an unauthenticated oracle.
    if let Err(error) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &error);
    }
    let attempt = match params
        .get("attemptId")
        .and_then(Value::as_str)
        .ok_or(BridgeError::InvalidRequest { field: "attemptId" })
        .and_then(bridge_core::ids::AttemptId::parse)
    {
        Ok(attempt) => attempt,
        Err(error) => return bridge_err_to_jsonrpc(id, &error),
    };
    match srv.coordinator().attempt_status(&attempt).await {
        Ok(record) => jsonrpc_ok(id, json!({ "attempt": record })),
        Err(error) => bridge_err_to_jsonrpc(id, &error),
    }
}

/// Bridge-private, read-only: the in-flight turns registered under `taskId` (a served task id,
/// or a served unary request's execution id), for a client heartbeat. `TaskNotFound` when no
/// turn is in flight under it. Same authorization as `AttemptStatus`.
async fn task_liveness_rpc(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(error) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &error);
    }
    let task = match params
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or(BridgeError::InvalidRequest { field: "taskId" })
        .and_then(TaskId::parse)
    {
        Ok(task) => task,
        Err(error) => return bridge_err_to_jsonrpc(id, &error),
    };
    let turns = srv.liveness_board.snapshot(task.as_str());
    if turns.is_empty() {
        return bridge_err_to_jsonrpc(id, &BridgeError::TaskNotFound);
    }
    jsonrpc_ok(id, json!({ "turns": turns }))
}

async fn session_list(srv: Arc<InboundServer>, headers: HeaderMap, id: Value) -> Response {
    if let Err(e) = authorize_admin_rpc(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    jsonrpc_ok(id, session_list_payload(&srv).await)
}

async fn session_status(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    let ctx = match context_id_arg(&params) {
        Ok(c) => c,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    match srv.coordinator().status(Some(ctx.clone()), None).await {
        Ok(StatusDto::Session(s)) => {
            let mut result = json!({
                "contextId": ctx.as_str(),
                "state": s.state,
                "agent": s.agent,
                "generation": s.generation,
                "idleAgeMs": s.idle_age_ms,
                "capabilities": {
                    "loadSession": s.capabilities.load_session,
                    "resume": s.capabilities.resume,
                    "close": s.capabilities.close,
                    "list": s.capabilities.list,
                    "delete": s.capabilities.delete,
                },
                "usage": {
                    "used": s.usage.used,
                    "size": s.usage.size,
                    "windowFraction": srv
                        .coordinator()
                        .session_manager
                        .status(&ctx)
                        .await
                        .and_then(|info| info.window_fraction())
                        .unwrap_or(0.0),
                    "overThreshold": s.over_threshold,
                    "cost": s.usage.cost.as_ref().map(|c| serde_json::json!({
                        "amount": c.amount, "currency": c.currency
                    })),
                    "atMs": s.usage.at_ms,
                },
                "pendingPermissions": srv.permission_registry()
                    .as_ref()
                    .map(|r| r.pending(&ctx))
                    .unwrap_or_default(),
            });
            if let Some(terminal) = s.usage.terminal.as_ref() {
                result["usage"]["terminal"] =
                    serde_json::to_value(terminal).expect("TerminalUsage serializes");
            }
            if let Some(trace) = s.trace {
                result["trace"] = serde_json::to_value(trace).expect("TraceRefs serializes");
            }
            jsonrpc_ok(id, result)
        }
        Ok(StatusDto::Task(_)) => {
            bridge_err_to_jsonrpc(id, &BridgeError::InvalidRequest { field: "contextId" })
        }
        Err(e) => bridge_err_to_jsonrpc(id, &e),
    }
}

async fn session_inject(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    if let Err(error) = srv.coordinator().refuse_governed_unsupported_route() {
        return bridge_err_to_jsonrpc(id, &error);
    }
    let params = match InjectParams::from_a2a(&params) {
        Ok(p) => p,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    let ctx = params.context.clone();
    // #10 slice 3/7: route inject through the Coordinator — its session_manager IS the
    // shared handle, so this is the same call.
    match srv.coordinator().inject(params.into_request()).await {
        Ok(queued) => jsonrpc_ok(id, json!({ "contextId": ctx.as_str(), "queued": queued })),
        Err(e) => bridge_err_to_jsonrpc(id, &e),
    }
}

async fn session_permit(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    let params = match PermitParams::from_a2a(&params) {
        Ok(p) => p,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    // #10 slice 3/7: route permit through the Coordinator — same shared
    // PermissionRegistry. A server without the interactive-permission registry has no
    // pending rendezvous to resolve (returns false).
    let resolved = srv.coordinator().permit(params).await.unwrap_or(false);
    jsonrpc_ok(id, json!({ "resolved": resolved }))
}

async fn session_release(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    let sm = srv.session_manager().clone();
    let ctx = match context_id_arg(&params) {
        Ok(c) => c,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    let runs = srv.workflow_runs().lock().await;
    if runs.contains_key(&ctx) {
        return bridge_err_to_jsonrpc(id, &BridgeError::HandleBusy);
    }
    sm.release_with_children(&ctx).await;
    drop(runs);
    jsonrpc_ok(id, json!({ "contextId": ctx.as_str(), "released": true }))
}

async fn session_clear(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    // #10 slice 5/7: delegate to `coordinator.clear(force)`. The Coordinator holds the
    // SAME shared workflow_runs busy-guard + session_manager, so the busy-check +
    // `clear_with_children(force)` run over the same instances under the same lock scope.
    // `force = true` fires an in-flight warm turn's abort token.
    let ctx = match context_id_arg(&params) {
        Ok(c) => c,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    let force = params
        .get("force")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    match srv.coordinator().clear(ctx.clone(), force).await {
        Ok(crate::session_manager::ResetOutcome::Cleared { generation }) => jsonrpc_ok(
            id,
            json!({ "contextId": ctx.as_str(), "cleared": true, "generation": generation }),
        ),
        Ok(crate::session_manager::ResetOutcome::NotFound) => {
            bridge_err_to_jsonrpc(id, &BridgeError::SessionNotFound)
        }
        Err(e) => bridge_err_to_jsonrpc(id, &e),
    }
}

async fn session_compact(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    let Some(admission) = srv.drain.try_admit() else {
        return draining_response(id);
    };
    if let Err(error) = srv.coordinator().refuse_governed_unsupported_route() {
        return bridge_err_to_jsonrpc(id, &error);
    }
    let sm = srv.session_manager().clone();
    let ctx = match context_id_arg(&params) {
        Ok(c) => c,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    // Run compact on a DETACHED task so a dropped caller future (client disconnect / request-timeout layer)
    // cannot strand the handle in `Compacting`: the spawned task always drives compact_session to its
    // commit-or-EXPIRE resolution. The handler awaits the join handle for the normal response; if the caller
    // future is dropped, only this await is dropped — the task keeps running. (Whole-branch review fix; compact
    // widens the claim-held-across-await window to a full summarize turn.)
    let outcome = {
        let sm = sm.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let _admission = admission;
            let owner = bridge_core::ids::AttemptIdentity::initial()?;
            let snapshot_with_billing = sm.compaction_snapshot_with_billing(&ctx).await?;
            let (snapshot, billing) = match snapshot_with_billing {
                Some((snapshot, billing)) => (Some(snapshot), billing),
                None => (None, None),
            };
            let (agent, config) = snapshot
                .as_ref()
                .map(|s| (s.agent.as_str().to_owned(), Some(s.config.clone())))
                .unwrap_or_else(|| ("unknown".into(), None));
            let mut usage = srv
                .coordinator()
                .prepare_usage_selection_with_billing(
                    owner,
                    agent,
                    config,
                    "compaction",
                    None,
                    billing.as_ref(),
                )
                .await?;
            let result = sm
                .compact_session_prepared(&ctx, &snapshot, |backend, session| {
                    let usage = usage.take();
                    async move {
                        match usage {
                            Some(usage) => {
                                bridge_coordinator::compact::summarize_collect_accounted(
                                    backend,
                                    session,
                                    Some(usage),
                                )
                                .await
                            }
                            None => {
                                bridge_coordinator::compact::summarize_collect(backend, session)
                                    .await
                            }
                        }
                    }
                })
                .await;
            // NotFound never invokes summarize, so its unused preparation must settle too.
            let result = match result {
                Ok(crate::session_manager::ResetOutcome::NotFound) => {
                    Err(BridgeError::SessionNotFound)
                }
                result => result,
            };
            bridge_core::translator::settle_usage_preparation_v1(result.map_err(Into::into), usage)
                .await
                .map(|(result, _)| result)
                .map_err(|failure| failure.surfaced_error())
        })
        .await
    };
    match outcome {
        Ok(Ok(crate::session_manager::ResetOutcome::Cleared { generation })) => jsonrpc_ok(
            id,
            json!({ "contextId": ctx.as_str(), "compacted": true, "generation": generation }),
        ),
        Ok(Ok(crate::session_manager::ResetOutcome::NotFound)) => {
            bridge_err_to_jsonrpc(id, &BridgeError::SessionNotFound)
        }
        Ok(Err(e)) => bridge_err_to_jsonrpc(id, &e),
        Err(_join) => bridge_err_to_jsonrpc(
            id,
            &BridgeError::AgentCrashed {
                reason: "compact task failed".into(),
            },
        ),
    }
}

async fn session_cancel(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    let sm = srv.session_manager().clone();
    let ctx = match context_id_arg(&params) {
        Ok(c) => c,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    let token = { srv.workflow_runs().lock().await.get(&ctx).cloned() };
    if let Some(t) = &token {
        t.cancel();
    }
    let swept = sm.cancel_with_children(&ctx).await;
    match (token.is_some(), swept) {
        (_, Ok(())) => jsonrpc_ok(id, json!({ "contextId": ctx.as_str(), "canceled": true })),
        (true, Err(BridgeError::SessionNotFound)) => {
            jsonrpc_ok(id, json!({ "contextId": ctx.as_str(), "canceled": true }))
        }
        (_, Err(e)) => bridge_err_to_jsonrpc(id, &e),
    }
}

/// `GetTask` -> return the task's last-known state (v1 stub from the store).
async fn get_task(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(error) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &error);
    }
    let task = match task_id_from_params(&params) {
        Ok(t) => t,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    // Durable task row first (detached workflows).
    match srv.task_store().get(&task).await {
        Ok(Some(rec)) => {
            let (state, artifacts) = task_record_to_a2a(&rec);
            let locator = match srv.task_store().get_attempt_locator(&rec.id).await {
                Ok(locator) => locator,
                Err(error) => return bridge_err_to_jsonrpc(id, &error),
            };
            let metadata =
                match durable_task_metadata(srv.task_store(), &rec.id, locator.as_ref()).await {
                    Ok(metadata) => metadata,
                    Err(error) => return bridge_err_to_jsonrpc(id, &error),
                };
            let t = a2a::Task {
                id: rec.id.as_str().to_owned(),
                context_id: rec.id.as_str().to_owned(),
                status: a2a::TaskStatus {
                    state,
                    message: None,
                    timestamp: None,
                },
                artifacts,
                history: None,
                metadata,
            };
            return jsonrpc_ok(id, json!({ "task": t }));
        }
        Ok(None) => {} // not a detached task — fall through to the heuristic
        Err(error) => return bridge_err_to_jsonrpc(id, &error),
    }
    // Fallback: session-mapping heuristic (non-workflow tasks; unchanged).
    let known = matches!(srv.store.session_for(&task).await, Ok(Some(_)));
    let state = if known {
        "TASK_STATE_WORKING"
    } else {
        "TASK_STATE_SUBMITTED"
    };
    jsonrpc_ok(
        id,
        json!({ "task": { "id": task.as_str(), "state": state } }),
    )
}

async fn list_tasks(
    srv: Arc<InboundServer>,
    _headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
    match srv.task_store().list(limit).await {
        Ok(recs) => {
            let tasks: Vec<Value> = recs
                .iter()
                .map(|r| {
                    json!({
                        "id": r.id.as_str(),
                        "workflow": r.workflow,
                        "state": r.status.as_str(),
                        "updated_ms": r.updated_ms,
                        "batch_id": r.batch_id.as_ref().map(|b| b.as_str()),
                        "item_id": r.item_id,
                    })
                })
                .collect();
            jsonrpc_ok(id, json!({ "tasks": tasks }))
        }
        Err(e) => bridge_err_to_jsonrpc(id, &e),
    }
}

#[derive(serde::Deserialize)]
struct RunBatchRpcParams {
    workflow: String,
    concurrency: Option<u32>,
    items: Vec<RunBatchRpcItem>,
}

#[derive(serde::Deserialize)]
struct RunBatchRpcItem {
    item_id: Option<String>,
    input: String,
    session_cwd: Option<String>,
}

#[derive(serde::Deserialize)]
struct BatchIdRpcParams {
    id: String,
}

#[derive(serde::Deserialize)]
struct BatchListRpcParams {
    limit: Option<usize>,
}

async fn run_batch_rpc(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    let Some(_admission) = srv.drain.try_admit() else {
        return draining_response(id);
    };
    let Some(bdeps) = batch_deps(&srv) else {
        return jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "batch not configured");
    };
    let params: RunBatchRpcParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(_) => return jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "invalid RunBatch params"),
    };
    if params.items.is_empty() {
        return jsonrpc_err(
            id,
            JSONRPC_INVALID_REQUEST,
            "RunBatch items must not be empty",
        );
    }

    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::with_capacity(params.items.len());
    for (idx, item) in params.items.into_iter().enumerate() {
        let item_id = item.item_id.unwrap_or_else(|| idx.to_string());
        if item_id.is_empty() {
            return jsonrpc_err(
                id,
                JSONRPC_INVALID_REQUEST,
                "RunBatch item_id must not be empty",
            );
        }
        if !seen.insert(item_id.clone()) {
            return jsonrpc_err(
                id,
                JSONRPC_INVALID_REQUEST,
                &format!("duplicate RunBatch item_id: {item_id}"),
            );
        }
        let session_cwd = match item.session_cwd {
            Some(raw) => {
                match validate_cwd_str(&raw, bdeps.allowed_cwd_root.as_ref(), "batch.item.cwd") {
                    Ok(cwd) => Some(cwd.as_str().to_string()),
                    Err(_) => {
                        return jsonrpc_err(
                            id,
                            JSONRPC_INVALID_REQUEST,
                            &format!("invalid batch.item.cwd for item_id: {item_id}"),
                        );
                    }
                }
            }
            None => None,
        };
        if let Err(e) = bridge_core::task_spec::validate_input(&item.input) {
            return jsonrpc_err(
                id,
                JSONRPC_INVALID_REQUEST,
                &format!(
                    "invalid task-spec for item_id {item_id}: {}",
                    e.client_message()
                ),
            );
        }
        items.push(BatchItem {
            item_id,
            input: item.input,
            session_cwd,
        });
    }

    // #10 slice 2/7: run on the Coordinator's shared BatchRuntime. The per-item
    // validation above (against the wire cwd-gate root, via `bdeps.allowed_cwd_root`)
    // is PRESERVED; the Coordinator's re-validation with its own root is a no-op on
    // the already-normalized absolute cwds (`validate_cwd_str(_, None, _)` just
    // re-parses).
    let bp = bridge_coordinator::batch::BatchParams {
        workflow: params.workflow,
        concurrency: params.concurrency,
        items,
    };
    match srv.coordinator().run_batch(bp).await {
        Ok(bid) => jsonrpc_ok(id, json!({ "batchId": bid.as_str() })),
        Err(e) => bridge_err_to_jsonrpc(id, &e),
    }
}

async fn batch_status_rpc(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    if batch_deps(&srv).is_none() {
        return jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "batch not configured");
    }
    let params: BatchIdRpcParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(_) => return jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "invalid BatchStatus params"),
    };
    let bid = match BatchId::parse(params.id) {
        Ok(bid) => bid,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    // #10 slice 2/7: delegate to the Coordinator (same shared runtime + task_store).
    match srv.coordinator().batch_status(&bid).await {
        Ok(summary) => jsonrpc_ok(id, json!(summary)),
        Err(e) => bridge_err_to_jsonrpc(id, &e),
    }
}

async fn batch_list_rpc(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    if batch_deps(&srv).is_none() {
        return jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "batch not configured");
    }
    let params: BatchListRpcParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(_) => return jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "invalid BatchList params"),
    };
    // #10 slice 2/7: delegate to the Coordinator (same shared runtime + task_store).
    let limit = params.limit.unwrap_or(50);
    match srv.coordinator().batch_list(limit).await {
        Ok(batches) => jsonrpc_ok(id, json!({ "batches": batches })),
        Err(e) => bridge_err_to_jsonrpc(id, &e),
    }
}

async fn cancel_batch_rpc(
    srv: Arc<InboundServer>,
    headers: HeaderMap,
    id: Value,
    params: Value,
) -> Response {
    if let Err(e) = authorize_headers(&srv, &headers) {
        return bridge_err_to_jsonrpc(id, &e);
    }
    if batch_deps(&srv).is_none() {
        return jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "batch not configured");
    }
    let params: BatchIdRpcParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(_) => return jsonrpc_err(id, JSONRPC_INVALID_REQUEST, "invalid CancelBatch params"),
    };
    let bid = match BatchId::parse(params.id) {
        Ok(bid) => bid,
        Err(e) => return bridge_err_to_jsonrpc(id, &e),
    };
    // #10 slice 2/7: delegate to the Coordinator (same shared runtime + task_store).
    match srv.coordinator().cancel_batch(&bid).await {
        Ok(canceled) => jsonrpc_ok(id, json!({ "canceled": canceled })),
        Err(e) => bridge_err_to_jsonrpc(id, &e),
    }
}

/// Map a durable `TaskRecord` to (A2A state, artifacts). `Interrupted` collapses
/// to `failed` at the wire (reason in the artifact).
fn task_record_to_a2a(
    rec: &bridge_core::task_store::TaskRecord,
) -> (a2a::TaskState, Option<Vec<a2a::Artifact>>) {
    use bridge_core::task_store::TaskRecordStatus;
    let state = match rec.status {
        TaskRecordStatus::Working => a2a::TaskState::Working,
        TaskRecordStatus::Completed => a2a::TaskState::Completed,
        TaskRecordStatus::Failed => a2a::TaskState::Failed,
        TaskRecordStatus::Canceled => a2a::TaskState::Canceled,
        TaskRecordStatus::Interrupted => a2a::TaskState::Failed,
    };
    // Surface the result (success) or the error text (failed/interrupted) as the artifact.
    let payload = rec.result.clone().or_else(|| rec.error.clone());
    let artifacts = payload.map(|r| {
        vec![a2a::Artifact {
            artifact_id: a2a::new_artifact_id(),
            name: None,
            description: None,
            parts: vec![a2a::Part::text(r)],
            metadata: None,
            extensions: None,
        }]
    });
    (state, artifacts)
}

// ---- JSON-RPC helpers ----

fn jsonrpc_ok(id: Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn jsonrpc_err(id: Value, code: i32, message: &str) -> Response {
    // JSON-RPC transport errors ride on HTTP 200 with an `error` member, which
    // is the conventional JSON-RPC-over-HTTP shape. We also set 400 for gate
    // rejections so plain HTTP clients see a failure status.
    let status = if code == JSONRPC_INVALID_REQUEST || code == JSONRPC_INVALID_PARAMS {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    (
        status,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        })),
    )
        .into_response()
}

fn jsonrpc_err_data(id: Value, code: i32, message: &str, data: Value) -> Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message, "data": data }
    }))
    .into_response()
}

/// The stable machine-readable reason a refusal carries on the wire, for the unary JSON-RPC error
/// (`error.data.reason`) and the streaming error frame (`reason`) alike. Only refused forks have one.
fn refusal_reason(error: &BridgeError) -> Option<&'static str> {
    match error {
        BridgeError::ForkRefused { reason } => Some(reason.code()),
        _ => None,
    }
}

/// Map a `BridgeError` to a JSON-RPC error using its disposition: request-level
/// rejections become INVALID_REQUEST; everything else (failed/suspended state)
/// becomes INTERNAL with the error's display message.
fn bridge_err_to_jsonrpc(id: Value, e: &BridgeError) -> Response {
    match e.disposition() {
        // Client-caused: `client_message()` is the (safe, helpful) Display.
        A2aDisposition::RejectRequest => {
            // A refused fork carries its stable reason where a client can branch on it.
            if let Some(reason) = refusal_reason(e) {
                return jsonrpc_err_data(
                    id,
                    JSONRPC_INVALID_REQUEST,
                    &e.client_message(),
                    json!({ "reason": reason }),
                );
            }
            jsonrpc_err(id, JSONRPC_INVALID_REQUEST, &e.client_message())
        }
        // Internal failure: the full reason (may carry infra detail) goes to logs;
        // the wire gets a static category via `client_message()`.
        A2aDisposition::SetState(_) => {
            tracing::warn!(error = %e, "request failed (internal)");
            if let BridgeError::AgentFailure { diagnostic } = e {
                let data = serde_json::to_value(
                    bridge_core::failure_wire::FailureDiagnosticWire::from(diagnostic.as_ref()),
                )
                .expect("bounded failure wire serializes");
                jsonrpc_err_data(id, JSONRPC_INTERNAL, &e.client_message(), data)
            } else {
                jsonrpc_err(id, JSONRPC_INTERNAL, &e.client_message())
            }
        }
    }
}

// ---- params extraction ----

/// Extract the bearer token from the `Authorization` header, if present.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(|s| s.to_string())
}

/// Pull a task id from the JSON-RPC params, accepting either `taskId`/`task_id`
/// or a nested `message.taskId`. Falls back to a generated id for fresh sends.
fn task_id_from_params(params: &Value) -> Result<TaskId, BridgeError> {
    let candidate = params
        .get("id")
        .or_else(|| params.get("taskId"))
        .or_else(|| params.get("task_id"))
        .or_else(|| params.get("message").and_then(|m| m.get("taskId")))
        .and_then(|v| v.as_str());
    match candidate {
        Some(s) if !s.is_empty() => TaskId::parse(s),
        // Fresh SendMessage with no task id: synthesize a stable stub id.
        _ => TaskId::parse("task-1"),
    }
}

/// A2A contextId: `message.contextId` (camelCase) → top-level `contextId` → `a2a-bridge.context`
/// metadata fallback. `None` if absent; empty → error.
fn context_id_from_params(params: &Value) -> Result<Option<ContextId>, BridgeError> {
    let raw = params
        .get("message")
        .and_then(|m| m.get("contextId"))
        .and_then(|v| v.as_str())
        .or_else(|| params.get("contextId").and_then(|v| v.as_str()))
        .or_else(|| {
            params
                .get("message")
                .and_then(|m| m.get("metadata"))
                .and_then(|md| md.get("a2a-bridge.context"))
                .and_then(|v| v.as_str())
        });
    match raw {
        Some(s) => Ok(Some(ContextId::parse(s)?)),
        None => Ok(None),
    }
}

/// `a2a-bridge.fork_from` from `message.metadata`: the context whose agent session the request's new
/// context forks. Absent → `None`; present but not a valid context id → `InvalidRequest`.
fn fork_from_params(params: &Value) -> Result<Option<ContextId>, BridgeError> {
    source_context(params, "a2a-bridge.fork_from")
}
fn source_context(params: &Value, field: &'static str) -> Result<Option<ContextId>, BridgeError> {
    params
        .pointer("/message/metadata")
        .and_then(|m| m.get(field))
        .map(|v| {
            let raw = v.as_str().ok_or(BridgeError::InvalidRequest { field })?;
            ContextId::parse(raw).map_err(|_| BridgeError::InvalidRequest { field })
        })
        .transpose()
}

/// Whether the request's `a2a-bridge.cwd` is a well-formed path that lies outside `allowed_root`
/// (as opposed to being malformed): the one cwd failure a fork reports with its own reason.
fn cwd_escapes_root(params: &Value, allowed_root: Option<&str>) -> bool {
    let cwd = params
        .get("message")
        .and_then(|m| m.get("metadata"))
        .and_then(|md| md.get("a2a-bridge.cwd"))
        .and_then(Value::as_str)
        .and_then(|s| SessionCwd::parse(s).ok());
    let root = allowed_root.and_then(|root| SessionCwd::parse(root).ok());
    matches!((cwd, root), (Some(cwd), Some(root)) if !cwd.is_under(&root))
}

/// Parse an effort-level string into the `Effort` enum, returning
/// `BridgeError::InvalidRequest{field:"effort"}` for unrecognised strings.
fn parse_effort_meta(s: &str) -> Result<bridge_core::domain::Effort, BridgeError> {
    s.parse::<bridge_core::domain::Effort>()
        .map_err(|_| BridgeError::InvalidRequest { field: "effort" })
}

/// Extract and validate the per-request `a2a-bridge.cwd` from `message.metadata`.
///
/// - Absent key → `Ok(None)`.
/// - Present key → structural validation via [`SessionCwd::parse`]; an invalid path
///   returns `BridgeError::InvalidRequest { field: "a2a-bridge.cwd" }`.
/// - If `allowed_root` is `Some(root)`: the cwd must satisfy `cwd.is_under(root)`;
///   a cwd outside the root also returns `InvalidRequest`.
///
/// Tested directly by unit tests; called by `gate()` before minting a task id.
fn session_cwd_from_params(
    params: &Value,
    allowed_root: Option<&str>,
) -> Result<Option<SessionCwd>, BridgeError> {
    let raw = params
        .get("message")
        .and_then(|m| m.get("metadata"))
        .and_then(|md| md.get("a2a-bridge.cwd"))
        .and_then(|v| v.as_str());
    let Some(s) = raw else {
        return Ok(None);
    };
    let cwd = SessionCwd::parse(s)?;
    if let Some(root_str) = allowed_root {
        let root = SessionCwd::parse(root_str).map_err(|_| BridgeError::InvalidRequest {
            field: "a2a-bridge.cwd",
        })?;
        if !cwd.is_under(&root) {
            return Err(BridgeError::InvalidRequest {
                field: "a2a-bridge.cwd",
            });
        }
    }
    Ok(Some(cwd))
}

/// Extract `TaskMeta` from JSON-RPC params.
///
/// Reads from `params.message.metadata`:
/// - `a2a-bridge.skill`  → `TaskMeta::skill`
/// - `a2a-bridge.agent`  → `TaskMeta::agent` (if present, must be non-empty; absent → `None`)
/// - `a2a-bridge.model` / `a2a-bridge.effort` / `a2a-bridge.mode` → `TaskMeta::overrides`
///
/// Returns `Err(BridgeError::InvalidRequest)` if `agent` is present but empty/invalid,
/// or if `effort` is present but not one of the recognised tier strings.
fn task_meta_from_params(params: &Value) -> Result<TaskMeta, BridgeError> {
    let metadata = params.get("message").and_then(|m| m.get("metadata"));

    let skill = metadata
        .and_then(|md| md.get("a2a-bridge.skill"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    // Agent: if the key is present, parse it (rejects empty → InvalidRequest); if absent → None.
    // Remap the AgentId newtype's `field: "AgentId"` to the wire field name `"agent"`
    // so the JSON-RPC error points at the `a2a-bridge.agent` metadata key (Task-9 nit).
    let agent = match metadata
        .and_then(|md| md.get("a2a-bridge.agent"))
        .and_then(|v| v.as_str())
    {
        Some(s) => Some(
            bridge_core::ids::AgentId::parse(s)
                .map_err(|_| BridgeError::InvalidRequest { field: "agent" })?,
        ),
        None => None,
    };

    // Per-request overrides: build Some(AgentOverride) if ANY of the three override keys is present.
    let model = metadata
        .and_then(|md| md.get("a2a-bridge.model"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let effort = match metadata
        .and_then(|md| md.get("a2a-bridge.effort"))
        .and_then(|v| v.as_str())
    {
        Some(s) => Some(parse_effort_meta(s)?),
        None => None,
    };
    let mode = metadata
        .and_then(|md| md.get("a2a-bridge.mode"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let overrides = if model.is_some() || effort.is_some() || mode.is_some() {
        Some(bridge_core::domain::AgentOverride {
            model,
            effort,
            mode,
        })
    } else {
        None
    };

    Ok(TaskMeta {
        skill,
        agent,
        overrides,
    })
}

/// Pull message parts from params, extracting real text content.
///
/// Priority:
/// 1. If `message.parts` is a non-empty array, map each TEXT element's `text`
///    field to a `Part { text }`. An element contributes text only when its
///    `kind` is `"text"` (or absent — lenient); `data`/`file`/other-kind parts
///    are NOT prompt text and are skipped (so a `data` part's stray `text`
///    field is not misread as a prompt). If the `parts` array yields no usable
///    text (e.g. only `data` parts, or only blank text) it FALLS THROUGH to (2).
/// 2. Else if `message.text` is non-blank, one `Part { text }`.
/// 3. Else if a top-level `text` field is non-blank, one `Part { text }`.
/// 4. Otherwise empty vec — `gate()` rejects an empty result as a client error.
///
/// Blank/whitespace-only text never counts as content at any level.
fn parts_from_params(params: &Value) -> Vec<Part> {
    let message = params.get("message");

    // A non-blank text Part (blank/whitespace-only text never counts as content).
    let part = |t: &str| {
        let t = t.trim();
        (!t.is_empty()).then(|| Part {
            text: t.to_string(),
        })
    };

    // 1. message.parts array — TEXT parts only (kind=="text" or absent ⇒ lenient).
    //    If the array yields NO usable text (empty, or only data/file/blank parts)
    //    we FALL THROUGH to message.text rather than returning empty — so e.g.
    //    `{parts:[{kind:"file"}], text:"summarize"}` still uses "summarize".
    if let Some(parts_arr) = message
        .and_then(|m| m.get("parts"))
        .and_then(|p| p.as_array())
    {
        let texts: Vec<Part> = parts_arr
            .iter()
            .filter_map(|elem| {
                let is_text = matches!(
                    elem.get("kind").and_then(|k| k.as_str()),
                    Some("text") | None
                );
                if !is_text {
                    return None;
                }
                elem.get("text").and_then(|t| t.as_str()).and_then(part)
            })
            .collect();
        if !texts.is_empty() {
            return texts;
        }
    }

    // 2. message.text
    if let Some(p) = message
        .and_then(|m| m.get("text"))
        .and_then(|t| t.as_str())
        .and_then(part)
    {
        return vec![p];
    }

    // 3. top-level text
    if let Some(p) = params.get("text").and_then(|t| t.as_str()).and_then(part) {
        return vec![p];
    }

    vec![]
}

fn locator_snapshot_seq(snapshot: &FoldedProgressSnapshot) -> i64 {
    let cut = snapshot.snap.cut_seq.max(0);
    if snapshot
        .locator
        .as_ref()
        .and_then(|locator| locator.telemetry_unavailable)
        .is_some()
    {
        snapshot
            .snap
            .terminal_seq
            .map_or(cut, |terminal| terminal.saturating_sub(1))
    } else {
        cut
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};
    use bridge_core::diagnostics::{
        DiagnosticFailureClass, DiagnosticPhase, DiagnosticRedactor, FailureDiagnostic,
        FailureDiagnosticInput, FailureDisposition,
    };
    use bridge_core::domain::RouteTarget;
    use bridge_core::domain::{AgentEntry, AgentKind, RegistrySnapshot, SessionSpec};
    use bridge_core::domain::{
        AuthContext, PeerTaskId, PendingRequest, PermissionDecision, PermissionRequest,
        SessionContext,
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
            error: BridgeError::AgentFailure { diagnostic: Box::new(serde_json::from_value(json!({
                "schema_version":1, "failed_phase":"prompt_start", "class":"quota_exhausted",
                "disposition":"fatal", "code":"test.rejected", "summary":"original rejection",
                "causes":[], "stderr_observed":false, "stderr_line_count":0,
                "prompt_may_have_been_accepted":false
            })).unwrap()) },
            prompt_open: true, releases: AtomicUsize::new(0), release_gate: Mutex::new(None),
            release_completed: Default::default(), cancels: AtomicUsize::new(0), cancel_completed: Default::default(),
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
            let run = FrozenFallbackInvocationV1::freeze(vec![chain.clone()], chain.source.clone())
                .unwrap();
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
        fn with_entries(
            default: &str,
            agents: Vec<(AgentEntry, Arc<dyn AgentBackend>)>,
        ) -> Arc<Self> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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

        fn terminal_evidence_capability(
            &self,
        ) -> bridge_core::terminal_evidence::EvidenceCapability {
            bridge_core::terminal_evidence::EvidenceCapability::V1
        }

        fn bridge_owned_acp_child_liveness(
            &self,
        ) -> bridge_core::terminal_evidence::AcpChildLiveness {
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

    /// Backend whose turn ends with `Update::Done{stop_reason:STOP_REASON_CANCELLED}` (the
    /// ACP wire string for a user-cancelled turn). Used to prove the local producer
    /// reports `Canceled` (not `Completed`).
    struct CancelledBackend;
    #[async_trait::async_trait]
    impl AgentBackend for CancelledBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        fn route_before_default(
            &self,
            meta: &TaskMeta,
        ) -> Result<Option<RouteTarget>, BridgeError> {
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
                    if let Some(message) = params.get_mut("message").and_then(Value::as_object_mut)
                    {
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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(false));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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

            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));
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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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

            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));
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

            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(false));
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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));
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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(false));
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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(false));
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
                    bridge_observ::PrometheusObserver::new(
                        bridge_observ::LabelVocabulary::default(),
                    )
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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
            let srv =
                build_with_task_store_and_trace(store, Arc::new(AlwaysGrant), trace_cfg(true));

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
        let sr: a2a::StreamResponse = serde_json::from_str(last).unwrap_or_else(|e| {
            panic!("last data payload must parse as StreamResponse: {e}: {last}")
        });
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
        let omitted_body: Value =
            serde_json::from_str(&body_string(omitted_response).await).unwrap();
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
        let explicit_body: Value =
            serde_json::from_str(&body_string(explicit_response).await).unwrap();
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
            let history =
                Arc::new(bridge_core::workflow_history::MemoryWorkflowHistoryStore::new());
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
        assert!(
            parts_from_params(&serde_json::json!({"message":{"parts":[{"text":""}]}})).is_empty()
        );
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
        let params =
            |value: Value| json!({"message": {"metadata": {"a2a-bridge.fork_from": value}}});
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
        let bytes =
            futures::executor::block_on(to_bytes(response.into_body(), usize::MAX)).unwrap();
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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

        fn terminal_evidence_capability(
            &self,
        ) -> bridge_core::terminal_evidence::EvidenceCapability {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
                ContextId::parse(format!("parent-structured::workflow::{workflow}::node::n1"))
                    .unwrap();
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
                ContextId::parse(format!("{parent_raw}::workflow::{workflow_raw}::node::n1"))
                    .unwrap();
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
                turn_id: bridge_core::ids::TurnId::parse("turn-streaming-no-usage-disconnect")
                    .unwrap(),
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
        let registry =
            CountingRegistry::new("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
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
        let registry =
            CountingRegistry::new("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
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
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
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
            Err(BridgeError::InvalidRequest { field: "a2a-bridge.cwd" }) => {}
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
            other => panic!(
                "/work-evil must be rejected (component-wise, not str-prefix), got: {other:?}"
            ),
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
        let registry =
            CountingRegistry::new("a", vec![(bare_entry("a"), a as Arc<dyn AgentBackend>)]);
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

    async fn attempt_status_response(
        srv: Arc<InboundServer>,
        attempt_id: &str,
    ) -> (StatusCode, Value) {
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
        async fn create(
            &self,
            rec: &bridge_core::task_store::TaskRecord,
        ) -> Result<(), BridgeError> {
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

        async fn working_tasks(
            &self,
        ) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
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
        record.workflow_spec_json =
            Some(bridge_coordinator::detached::encode_workflow_spec(&graph));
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
            bridge_core::task_store::fold_journal_to_snapshot(&inputs.events, &inputs.scalars)
                .unwrap();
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
            bridge_core::task_store::fold_journal_to_snapshot(&inputs.events, &inputs.scalars)
                .unwrap();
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
            bridge_core::task_store::fold_journal_to_snapshot(&inputs.events, &inputs.scalars)
                .unwrap();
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
    async fn call_subscribe(
        srv: &Arc<InboundServer>,
        task_id: &str,
        cursor: Option<i64>,
    ) -> Response {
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
        let mut sink = crate::workflow_sink::DetachedProgressSink::new(
            store.clone(),
            task.clone(),
            hub.clone(),
        );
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
}
