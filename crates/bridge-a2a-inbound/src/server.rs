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
#[path = "server_tests.rs"]
mod tests;
