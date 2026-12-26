// acp_backend.rs — AcpBackend: a conformant ACP *client* over the
// `agent-client-protocol` SDK (=5.10.0). It drives `initialize`, lazy
// `session/new`, streaming `session/prompt` (fan-in of `session/update`
// notifications), and `session/cancel`.
//
// Spec §5.3 cancellation rule: completion is the prompt RESULT (stopReason
// "cancelled"), NOT the act of sending session/cancel. See Codex finding 2.
// Full cancel *completion* semantics live in Task 4; Task 3's `cancel` only
// latches + sends the notification.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthMethod, AuthMethodId, AuthenticateRequest, CancelNotification,
    CloseSessionRequest, CloseSessionResponse, ContentBlock, CreateTerminalRequest,
    CreateTerminalResponse, EnvVariable, ForkSessionRequest, InitializeRequest, InitializeResponse,
    KillTerminalRequest, KillTerminalResponse, McpServer, McpServerStdio, NewSessionRequest,
    PermissionOption, PermissionOptionKind, PlanEntryPriority, PlanEntryStatus, PromptRequest,
    PromptResponse, ReadTextFileRequest, ReadTextFileResponse, ReleaseTerminalRequest,
    ReleaseTerminalResponse, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionConfigId, SessionConfigOption,
    SessionConfigValueId, SessionId as AgentSessionId, SessionModeState, SessionNotification,
    SessionUpdate, SetSessionConfigOptionRequest, SetSessionModeRequest, SetSessionTitleRequest,
    StopReason, TerminalOutputRequest, TerminalOutputResponse, TextContent, ToolCallContent,
    ToolCallLocation, ToolCallStatus, ToolKind, WaitForTerminalExitRequest,
    WaitForTerminalExitResponse, WriteTextFileRequest, WriteTextFileResponse,
};
use agent_client_protocol::v1::{ConnectionTo, SentRequest};
use agent_client_protocol::{
    Agent, Client, ConnectTo, Error as AcpError, ErrorCode, JsonRpcMessage, JsonRpcRequest,
    JsonRpcResponse, Lines, UntypedMessage,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch, Mutex, Notify, OnceCell, OwnedMutexGuard};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::model_effort::{
    caps_from_config_options, effort_level_name, effort_opt, is_blocked_model,
    is_unsupported_effort_error, model_id_effort, model_values, resolve_effort, resolve_model,
    resolve_model_state, EffortDecision, ModelDecision, ModelResolutionError, EFFORT_ORDER,
};
use bridge_core::attempt_activity::{
    ActivityReason, AttemptPhase, AttemptRecorder, NoopAttemptRecorder,
};
use bridge_core::attestation::{
    nonce_hex, AttestedPrefixV1, CapabilityUnavailableReason, HarvestSanitizationMode,
    InvalidAttestationReason, NoAttestationReason, PrefixAttestationCapability,
    PrefixAttestationRequest, PrefixAttestationStatus, ATTESTED_PREFIX_BEGIN_TURN_METHOD,
    ATTESTED_PREFIX_CAPABILITIES_METHOD, ATTESTED_PREFIX_ISSUER_V1, ATTESTED_PREFIX_META_KEY,
};
use bridge_core::catalog::AgentCaps;
use bridge_core::diagnostics::{
    diagnostic_timestamp_ms, AuthenticationEvidenceInput, DiagnosticFailureClass,
    DiagnosticOperation, DiagnosticPhase, DiagnosticRedactor, FailureDiagnostic,
    FailureDiagnosticInput, FailureDisposition, PersistedPhaseTransition,
    PersistedPhaseTransitionInput, PhaseStatus, StderrRedaction, StderrScope,
};
use bridge_core::domain::{
    EffectiveConfig, Effort, PermissionDecision, PermissionRequest, PermitDecision, SessionContext,
    SessionSpec,
};
use bridge_core::error::{BridgeError, ForkRefusal};
use bridge_core::execution_policy::{BoundMcpDeliveryPayloadV1, BoundSessionSpecV1, Sha256HexV1};
use bridge_core::ids::{NodeId, SessionId};
use bridge_core::mcp::McpServerSpec;
use bridge_core::orch::{
    AgentSessionCaps, ContentSummary, OrchEventKind, PlanEntry as BridgePlanEntry, ReconcileOutcome,
};
use bridge_core::permission::{
    PendingPermissionView, PermKey, PermissionOptionView, PermissionRegistry, PermissionResolution,
    TurnMeta,
};
use bridge_core::ports::{
    AgentBackend, BackendCleanupDispositionV1, BackendObservers, BackendResourceFlightV1,
    BackendStream, DiagnosticObserver, PolicyEngine, PolicyOutcome, RichEventSink, Update,
    STOP_REASON_CANCELLED,
};
use bridge_core::resource_flight::BoundedRecoveryReasonV1;
use bridge_core::resource_flight::{ResourceActionDispositionV1, ResourceActionResultV1};
use bridge_core::retained_resource_flight::{CleanupDeadlineTransferV1, ResourceFlightOwnerV1};

use bridge_core::process::{
    DurableProcessFlightAttemptV3, DurableProcessFlightV3, OwnedProcessTreeV1, ProcessStderrCursor,
    ProcessStderrRing, ProcessStderrSnapshot,
};
use bridge_core::provider::{
    classify_acp_error_data, classify_opencode_go_region_message, AcpProviderProvenance,
    ProviderEvidence,
};
use bridge_core::reaper::{
    production_reap_fn, ContainerStartState, ReapController, ReapFailure, ReapFn,
};
use bridge_core::terminal_evidence::{
    EvidenceCapability, EvidenceCompleteness, SharedTurnEvidence, TerminalEvidenceSink,
    TurnEvidenceBinding, TurnEvidenceEnvelope, TURN_EVIDENCE_CONTROL_PREFIX,
    TURN_EVIDENCE_META_KEY, TURN_EVIDENCE_VERSION,
};
use bridge_core::turn_liveness::{
    resolve_turn_liveness_v1, ResolvedTurnLivenessV1, ToolCallPhaseV1, ToolObservationV1,
    TurnActivityV1, TurnLivenessBoard, TurnLivenessCauseV1, TurnLivenessProbeV1,
    TurnLivenessRequestV1, TurnLivenessSnapshotV1, TurnLivenessTracker, TurnLivenessTransitionV1,
    UsageTotalsKeyV1,
};

/// Default bound on the `initialize` handshake. A real agent that connects its
/// stdio but never sends the initialize response would otherwise hang
/// `connect`/`spawn` forever; on elapse we return a clear `BridgeError`.
const DEFAULT_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Default grace a `cancel` (or an early stream-drop) gives the agent to honor
/// `session/cancel` and return its terminal `StopReason::Cancelled` result
/// before we escalate. On elapse we SIGTERM→SIGKILL the whole agent process
/// (see [`AcpBackend::escalate_terminate`]) so a hung in-flight turn cannot hold
/// the per-session turn lock — and hang the caller's stream — forever.
const DEFAULT_CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a prompt driver still waits for the records of its stream start once its turn's
/// outcome has settled, when a liveness bound, the kill switch or the consumer leaving ended its
/// first wait for them. Fixed rather than the configurable cancel grace: it bounds the bridge's
/// own diagnostic observer, not the agent. Past it the turn ends without them (with its own
/// failure, or `acp.prompt.start_records_pending` if the agent finished it) and releases its turn
/// lock, and [`spawn_detached_start_records`] finishes them.
const PENDING_START_RECORDS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long [`spawn_detached_start_records`] drives the records it is handed, and the turn's
/// terminal transition after them, before it drops them.
const DETACHED_START_RECORDS_BOUND: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Default bound on the `/rename` exchange that names a newly minted agent
/// session (see [`AcpConfig::rename_new_sessions`]). The adapter answers the
/// command locally in well under a second; on elapse the mint goes on to
/// publish the session rather than wait for an adapter that is not answering.
const DEFAULT_RENAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Default deadline for one fork's setup (see [`AcpConfig::fork_timeout`]). The fork holds the
/// source's turn lock and its sibling-fork queue until `session/fork` is answered, and its target
/// stays unreleasable until configuration settles, so an adapter that stops answering must not
/// hold them forever; a healthy fork of even a long history is far below this.
const DEFAULT_FORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The longest name [`AcpBackend::rename_session_name`] derives.
const RENAME_NAME_MAX_CHARS: usize = 96;

/// The name given to an agent session whose bridge session key is empty.
const RENAME_NAME_FALLBACK: &str = "a2a-session";

/// Grace handed to `OwnedProcessTreeV1::terminate` between SIGTERM and the SIGKILL
/// escalation when we nuke the agent process on a cancel/drop timeout.
const TERMINATE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);
const CONTAINER_START_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

const SESSION_NEW_METHOD: &str = "session/new";
const SESSION_FORK_METHOD: &str = "session/fork";
const SESSION_SET_MODEL_METHOD: &str = "session/set_model";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefixAttestationTransport {
    #[default]
    Unsupported,
    PackagedCodexAcpAttested,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PrefixCapabilitiesRequest {}

impl JsonRpcMessage for PrefixCapabilitiesRequest {
    fn matches_method(method: &str) -> bool {
        method == ATTESTED_PREFIX_CAPABILITIES_METHOD
    }

    fn method(&self) -> &str {
        ATTESTED_PREFIX_CAPABILITIES_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(ATTESTED_PREFIX_CAPABILITIES_METHOD, self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != ATTESTED_PREFIX_CAPABILITIES_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl JsonRpcRequest for PrefixCapabilitiesRequest {
    type Response = PrefixCapabilitiesResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PrefixCapabilitiesResponse {
    protocol_version: u64,
    issuer_id: String,
}

impl JsonRpcResponse for PrefixCapabilitiesResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != ATTESTED_PREFIX_CAPABILITIES_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PrefixBeginTurnRequest {
    schema_version: u64,
    session_id: String,
    turn_id: String,
    enabled: bool,
    marker_nonce: String,
}

impl JsonRpcMessage for PrefixBeginTurnRequest {
    fn matches_method(method: &str) -> bool {
        method == ATTESTED_PREFIX_BEGIN_TURN_METHOD
    }

    fn method(&self) -> &str {
        ATTESTED_PREFIX_BEGIN_TURN_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(ATTESTED_PREFIX_BEGIN_TURN_METHOD, self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != ATTESTED_PREFIX_BEGIN_TURN_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl JsonRpcRequest for PrefixBeginTurnRequest {
    type Response = PrefixBeginTurnResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PrefixBeginTurnResponse {
    schema_version: u64,
    turn_id: String,
    accepted: bool,
}

impl JsonRpcResponse for PrefixBeginTurnResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != ATTESTED_PREFIX_BEGIN_TURN_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EvidenceAwarePromptRequest {
    #[serde(flatten)]
    prompt: PromptRequest,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<std::collections::BTreeMap<String, TurnEvidenceBinding>>,
}

impl EvidenceAwarePromptRequest {
    fn new(prompt: PromptRequest, binding: Option<TurnEvidenceBinding>) -> Self {
        let meta = binding.map(|binding| {
            std::collections::BTreeMap::from([(TURN_EVIDENCE_META_KEY.to_string(), binding)])
        });
        Self { prompt, meta }
    }
}

impl JsonRpcMessage for EvidenceAwarePromptRequest {
    fn matches_method(method: &str) -> bool {
        method == "session/prompt"
    }

    fn method(&self) -> &str {
        "session/prompt"
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new("session/prompt", self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != "session/prompt" {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

/// Minimum headroom reserved before a fork's outer deadline so best-effort
/// session naming (`session/set_title` or `/rename`) never starves publication
/// of an otherwise ready fork.
const FORK_RENAME_PUBLICATION_HEADROOM: std::time::Duration = std::time::Duration::from_millis(50);

struct MintRenamePlan {
    bound: Duration,
    fork_cutoff: Option<tokio::time::Instant>,
    use_set_title: bool,
}

fn deserialize_tolerant_usage<'de, D>(
    deserializer: D,
) -> Result<Option<agent_client_protocol::v1::schema::Usage>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

#[doc(hidden)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAwarePromptResponse {
    #[serde(flatten)]
    pub prompt: PromptResponse,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_tolerant_usage"
    )]
    pub usage: Option<agent_client_protocol::v1::schema::Usage>,
}

impl UsageAwarePromptResponse {
    pub fn new(stop_reason: StopReason) -> Self {
        Self {
            prompt: PromptResponse::new(stop_reason),
            usage: None,
        }
    }

    pub fn usage(mut self, usage: agent_client_protocol::v1::schema::Usage) -> Self {
        self.usage = Some(usage);
        self
    }
}

impl JsonRpcResponse for UsageAwarePromptResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != "session/prompt" {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

#[doc(hidden)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UsageAwarePromptRequest(pub PromptRequest);

impl JsonRpcMessage for UsageAwarePromptRequest {
    fn matches_method(method: &str) -> bool {
        method == "session/prompt"
    }

    fn method(&self) -> &str {
        "session/prompt"
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new("session/prompt", &self.0)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != "session/prompt" {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params).map(Self)
    }
}

impl JsonRpcRequest for UsageAwarePromptRequest {
    type Response = UsageAwarePromptResponse;
}

impl JsonRpcRequest for EvidenceAwarePromptRequest {
    type Response = UsageAwarePromptResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
struct ModelAwareNewSessionRequest(NewSessionRequest);

impl ModelAwareNewSessionRequest {
    fn new(inner: NewSessionRequest) -> Self {
        Self(inner)
    }
}

impl JsonRpcMessage for ModelAwareNewSessionRequest {
    fn matches_method(method: &str) -> bool {
        method == SESSION_NEW_METHOD
    }

    fn method(&self) -> &str {
        SESSION_NEW_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(SESSION_NEW_METHOD, &self.0)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_NEW_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params).map(Self)
    }
}

impl JsonRpcRequest for ModelAwareNewSessionRequest {
    type Response = ModelAwareNewSessionResponse;
}

/// `session/fork`, answered with the same model-aware shape as `session/new`: the adapters return
/// the forked session's `models` alongside the stable `modes`/`configOptions`, and the mint's
/// configuration steps read all three.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
struct ModelAwareForkSessionRequest(ForkSessionRequest);

impl JsonRpcMessage for ModelAwareForkSessionRequest {
    fn matches_method(method: &str) -> bool {
        method == SESSION_FORK_METHOD
    }

    fn method(&self) -> &str {
        SESSION_FORK_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(SESSION_FORK_METHOD, &self.0)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_FORK_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params).map(Self)
    }
}

impl JsonRpcRequest for ModelAwareForkSessionRequest {
    type Response = ModelAwareNewSessionResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ModelAwareNewSessionResponse {
    session_id: AgentSessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modes: Option<SessionModeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config_options: Option<Vec<SessionConfigOption>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    models: Option<SessionModelState>,
}

#[cfg(test)]
impl ModelAwareNewSessionResponse {
    fn new(session_id: impl Into<AgentSessionId>) -> Self {
        Self {
            session_id: session_id.into(),
            modes: None,
            config_options: None,
            models: None,
        }
    }

    fn modes(mut self, modes: Option<SessionModeState>) -> Self {
        self.modes = modes;
        self
    }

    fn config_options(mut self, config_options: Vec<SessionConfigOption>) -> Self {
        self.config_options = Some(config_options);
        self
    }

    fn models(mut self, models: Option<SessionModelState>) -> Self {
        self.models = models;
        self
    }
}

impl JsonRpcResponse for ModelAwareNewSessionResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_NEW_METHOD && method != SESSION_FORK_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct SessionModelState {
    #[serde(default)]
    current_model_id: String,
    #[serde(default)]
    available_models: Vec<SessionModel>,
}

impl SessionModelState {
    #[cfg(test)]
    fn new(current_model_id: impl Into<String>, model_ids: Vec<String>) -> Self {
        Self {
            current_model_id: current_model_id.into(),
            available_models: model_ids.into_iter().map(SessionModel::new).collect(),
        }
    }

    fn values(&self) -> Vec<String> {
        self.available_models
            .iter()
            .map(|model| model.model_id.clone())
            .collect()
    }

    fn supports_effort_suffix(&self) -> bool {
        self.available_models
            .iter()
            .any(|model| model_id_effort(&model.model_id).is_some())
    }

    fn with_current(mut self, current_model_id: impl Into<String>) -> Self {
        self.current_model_id = current_model_id.into();
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct SessionModel {
    model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[cfg(test)]
impl SessionModel {
    fn new(model_id: impl Into<String>) -> Self {
        let model_id = model_id.into();
        Self {
            name: Some(model_id.clone()),
            model_id,
            description: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SetSessionModelRequest {
    session_id: AgentSessionId,
    model_id: String,
}

impl SetSessionModelRequest {
    fn new(session_id: AgentSessionId, model_id: impl Into<String>) -> Self {
        Self {
            session_id,
            model_id: model_id.into(),
        }
    }
}

impl JsonRpcMessage for SetSessionModelRequest {
    fn matches_method(method: &str) -> bool {
        method == SESSION_SET_MODEL_METHOD
    }

    fn method(&self) -> &str {
        SESSION_SET_MODEL_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, AcpError> {
        UntypedMessage::new(SESSION_SET_MODEL_METHOD, self)
    }

    fn parse_message(method: &str, params: &serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_SET_MODEL_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast_params(params)
    }
}

impl JsonRpcRequest for SetSessionModelRequest {
    type Response = SetSessionModelResponse;
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SetSessionModelResponse {}

#[cfg(test)]
impl SetSessionModelResponse {
    fn new() -> Self {
        Self {}
    }
}

impl JsonRpcResponse for SetSessionModelResponse {
    fn into_json(self, _method: &str) -> Result<serde_json::Value, AcpError> {
        serde_json::to_value(self).map_err(AcpError::into_internal_error)
    }

    fn from_json(method: &str, value: serde_json::Value) -> Result<Self, AcpError> {
        if method != SESSION_SET_MODEL_METHOD {
            return Err(AcpError::method_not_found());
        }
        agent_client_protocol::util::json_cast(&value)
    }
}

const RICH_CONTENT_CAP: usize = 2048;
const RICH_VEC_CAP: usize = 64;
const PERMISSION_VIEW_CAP: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerStartFailure {
    TimedOut,
    ProcessExited,
    IdentityUnavailable,
}

impl ContainerStartFailure {
    fn code(self) -> &'static str {
        match self {
            Self::TimedOut => "container.runtime.start_timeout",
            Self::ProcessExited => "container.runtime.start_failed",
            Self::IdentityUnavailable => "container.runtime.identity_unavailable",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Self::TimedOut => "Container runtime did not start the ACP agent container in time",
            Self::ProcessExited => {
                "Container runtime left the ACP agent container unstarted when its client exited"
            }
            Self::IdentityUnavailable => {
                "Container runtime identity could not be captured at the start boundary"
            }
        }
    }
}

enum SpawnObservedFailure {
    Bridge(BridgeError),
    ContainerStart(ContainerStartFailure),
}

impl From<BridgeError> for SpawnObservedFailure {
    fn from(error: BridgeError) -> Self {
        Self::Bridge(error)
    }
}

struct UniqueJsonObjectMembers;

impl<'de> serde::Deserialize<'de> for UniqueJsonObjectMembers {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueJsonObjectMembersVisitor)
    }
}

struct UniqueJsonObjectMembersVisitor;

impl<'de> serde::de::Visitor<'de> for UniqueJsonObjectMembersVisitor {
    type Value = UniqueJsonObjectMembers;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON without duplicate object members")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_string<E>(self, _value: String) -> Result<Self::Value, E> {
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while sequence
            .next_element::<UniqueJsonObjectMembers>()?
            .is_some()
        {}
        Ok(UniqueJsonObjectMembers)
    }

    fn visit_map<A>(self, mut object: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut members = HashSet::new();
        while let Some(member) = object.next_key::<String>()? {
            if !members.insert(member) {
                return Err(<A::Error as serde::de::Error>::custom(
                    "duplicate JSON object member",
                ));
            }
            object.next_value::<UniqueJsonObjectMembers>()?;
        }
        Ok(UniqueJsonObjectMembers)
    }
}

fn validate_unique_acp_json_line(line: String) -> std::io::Result<String> {
    let mut deserializer = serde_json::Deserializer::from_str(&line);
    UniqueJsonObjectMembers::deserialize(&mut deserializer)
        .and_then(|_| deserializer.end())
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ACP JSON frame is malformed or contains duplicate object members",
            )
        })?;
    Ok(line)
}

fn validated_acp_transport<OB, IB>(outgoing: OB, incoming: IB) -> impl ConnectTo<Client> + 'static
where
    OB: futures::io::AsyncWrite + Send + 'static,
    IB: futures::io::AsyncRead + Send + 'static,
{
    use futures::io::BufReader;
    use futures::{AsyncBufReadExt, AsyncWriteExt, StreamExt};

    let incoming_lines = Box::pin(
        BufReader::new(incoming)
            .lines()
            .map(|line| line.and_then(validate_unique_acp_json_line)),
    );
    let outgoing_sink =
        futures::sink::unfold(Box::pin(outgoing), async move |mut writer, line: String| {
            let mut bytes = line.into_bytes();
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            Ok::<_, std::io::Error>(writer)
        });
    Lines::new(outgoing_sink, incoming_lines)
}

#[derive(Clone)]
struct AcpLifecycle {
    observer: Arc<dyn DiagnosticObserver>,
    redactor: DiagnosticRedactor,
    stderr: Option<(ProcessStderrRing, ProcessStderrCursor)>,
}

impl AcpLifecycle {
    fn new(
        observer: Arc<dyn DiagnosticObserver>,
        redactor: DiagnosticRedactor,
        stderr: Option<(ProcessStderrRing, ProcessStderrCursor)>,
    ) -> Self {
        Self {
            observer,
            redactor,
            stderr,
        }
    }

    fn stderr_snapshot(&self) -> Option<ProcessStderrSnapshot> {
        self.stderr
            .as_ref()
            .map(|(ring, cursor)| self.stderr_snapshot_since(ring, *cursor))
    }

    fn stderr_snapshot_since(
        &self,
        ring: &ProcessStderrRing,
        cursor: ProcessStderrCursor,
    ) -> ProcessStderrSnapshot {
        if self.observer.include_redacted_stderr() {
            ring.best_effort_since(cursor)
        } else {
            ring.metadata_since(cursor)
        }
    }

    async fn record(
        &self,
        phase: DiagnosticPhase,
        status: PhaseStatus,
        operation: Option<DiagnosticOperation>,
        code: Option<&'static str>,
        auth: Option<AuthenticationEvidenceInput>,
    ) -> Result<(), BridgeError> {
        let transition = PersistedPhaseTransition::build_static_code(
            PersistedPhaseTransitionInput {
                phase,
                status,
                at_ms: diagnostic_timestamp_ms(),
                operation,
                code: None,
                auth,
            },
            code,
            &self.redactor,
        )
        .map_err(|_| BridgeError::InvalidStateTransition)?;
        let event = bridge_core::diagnostics::DiagnosticEvent::new(transition, None)
            .map_err(|_| BridgeError::InvalidStateTransition)?;
        self.observer.record(event).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn failure(
        &self,
        phase: DiagnosticPhase,
        last_completed_phase: Option<DiagnosticPhase>,
        class: DiagnosticFailureClass,
        disposition: FailureDisposition,
        code: &'static str,
        summary: &'static str,
        cause: Option<String>,
        prompt_may_have_been_accepted: bool,
        stderr: Option<ProcessStderrSnapshot>,
        operation: Option<DiagnosticOperation>,
        auth: Option<AuthenticationEvidenceInput>,
    ) -> BridgeError {
        self.failure_with_retry_metadata(
            phase,
            last_completed_phase,
            class,
            disposition,
            code,
            summary,
            cause.into_iter().collect(),
            None,
            None,
            prompt_may_have_been_accepted,
            stderr,
            operation,
            auth,
            None,
        )
        .await
    }

    /// Records the `Failed` transition of a failure and returns the error it is reported as, or
    /// the observer's error. With `pending_start_records`, the records of the turn's stream start
    /// that are still pending: recording the failure now would put it ahead of them, or queue it
    /// behind them on a stalled observer, so [`spawn_detached_start_records`] takes both and
    /// records it after them, and the failure is reported at once.
    #[allow(clippy::too_many_arguments)]
    async fn failure_with_retry_metadata(
        &self,
        phase: DiagnosticPhase,
        last_completed_phase: Option<DiagnosticPhase>,
        class: DiagnosticFailureClass,
        disposition: FailureDisposition,
        code: &'static str,
        summary: &'static str,
        causes: Vec<String>,
        retry_after_ms: Option<u64>,
        reset_at_ms: Option<i64>,
        prompt_may_have_been_accepted: bool,
        stderr: Option<ProcessStderrSnapshot>,
        operation: Option<DiagnosticOperation>,
        auth: Option<AuthenticationEvidenceInput>,
        pending_start_records: Option<PendingStartRecords>,
    ) -> BridgeError {
        let built = self.failure_event(
            phase,
            last_completed_phase,
            class,
            disposition,
            code,
            summary,
            causes,
            retry_after_ms,
            reset_at_ms,
            prompt_may_have_been_accepted,
            stderr,
            operation,
            auth,
        );
        let (failure, event) = match built {
            Ok(built) => built,
            Err(error) => {
                if let Some(records) = pending_start_records {
                    spawn_detached_start_records(records, Arc::clone(&self.observer), None);
                }
                return error;
            }
        };
        match pending_start_records {
            Some(records) => {
                spawn_detached_start_records(records, Arc::clone(&self.observer), Some(event));
            }
            None => {
                if let Err(error) = self.observer.record(event).await {
                    return error;
                }
            }
        }
        BridgeError::agent_failure(failure)
    }

    /// Builds a failure diagnostic and the `Failed` transition that carries it, without
    /// recording either.
    #[allow(clippy::too_many_arguments)]
    fn failure_event(
        &self,
        phase: DiagnosticPhase,
        last_completed_phase: Option<DiagnosticPhase>,
        class: DiagnosticFailureClass,
        disposition: FailureDisposition,
        code: &'static str,
        summary: &'static str,
        causes: Vec<String>,
        retry_after_ms: Option<u64>,
        reset_at_ms: Option<i64>,
        prompt_may_have_been_accepted: bool,
        stderr: Option<ProcessStderrSnapshot>,
        operation: Option<DiagnosticOperation>,
        auth: Option<AuthenticationEvidenceInput>,
    ) -> Result<(FailureDiagnostic, bridge_core::diagnostics::DiagnosticEvent), BridgeError> {
        let stderr = stderr.or_else(|| self.stderr_snapshot());
        let stderr_line_count = stderr.as_ref().map_or(0, ProcessStderrSnapshot::line_count);
        let stderr_observed = stderr_line_count != 0;
        let stderr_tail = stderr.as_ref().and_then(|snapshot| {
            (!snapshot.retained_lines().is_empty()).then(|| snapshot.retained_lines().to_vec())
        });
        let stderr_redaction = stderr_tail.as_ref().map(|_| StderrRedaction::BestEffort);
        let failure = FailureDiagnostic::build_static_code(
            FailureDiagnosticInput {
                failed_phase: phase,
                last_completed_phase,
                class,
                disposition,
                code: String::new(),
                summary: summary.to_owned(),
                causes,
                stderr_observed,
                stderr_line_count,
                stderr_scope: stderr_observed.then_some(StderrScope::Process),
                stderr_tail,
                stderr_redaction,
                retry_after_ms,
                reset_at_ms,
                prompt_may_have_been_accepted,
            },
            code,
            &self.redactor,
        )
        .map_err(|_| BridgeError::InvalidStateTransition)?;
        let transition = PersistedPhaseTransition::build_static_code(
            PersistedPhaseTransitionInput {
                phase,
                status: PhaseStatus::Failed,
                at_ms: diagnostic_timestamp_ms(),
                operation,
                code: None,
                auth,
            },
            Some(code),
            &self.redactor,
        )
        .map_err(|_| BridgeError::InvalidStateTransition)?;
        let event =
            bridge_core::diagnostics::DiagnosticEvent::new(transition, Some(failure.clone()))
                .map_err(|_| BridgeError::InvalidStateTransition)?;
        Ok((failure, event))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AcpTraceEvent {
    ModelOptionsMissing,
    EffortBelowMinimum {
        advertised_count: u16,
    },
    EffortOptionMissing,
    MintEffortDropped {
        advertised_count: u16,
    },
    ConfigResolved {
        effort_applied: bool,
        fell_back: bool,
    },
    EffortFallback,
    EffortRequestRejected {
        rpc_code: i64,
    },
    EffortWalkdownExhausted {
        rpc_code: i64,
    },
    EffortWalkdownRetry {
        rpc_code: i64,
    },
    InitializeFailed,
    AuthMethodMismatch {
        advertised_count: u16,
    },
    PreAuthenticated {
        advertised_count: u16,
    },
    SessionCreateFailed,
    DiscoverySessionCreateFailed,
    PromptFailed,
    WarmConfigNotAdvertised,
    WarmConfigRejected,
    /// An attested-prefix control frame arrived after its turn's drain barrier
    /// (route already unregistered) and was dropped as post-terminal.
    PostTerminalControlFrameDropped,
    /// More tool calls were open at once than the turn's liveness tracker holds. The turn's
    /// silence clock stays paused for the rest of the turn; its work cutoff still applies.
    LivenessToolSetOverflow,
    /// A turn's outcome settled while the records of its stream start were still pending, and
    /// they did not finish within `PENDING_START_RECORDS_WAIT`. The turn reported its failure
    /// and released its turn lock without them; a detached flight owns them now. One of the
    /// three outcomes below follows for the same turn.
    PromptStartRecordsDetached,
    /// The detached flight recorded the start records and then the turn's terminal transition.
    DetachedStartRecordsRecorded,
    /// The observer refused one of the detached records; none was recorded after it.
    DetachedStartRecordsRefused,
    /// The detached flight ran out `DETACHED_START_RECORDS_BOUND` and dropped the records it
    /// had not finished; none was recorded after the one it was waiting on.
    DetachedStartRecordsAbandoned,
    ProcessFlightEscalationSettled,
    ProcessFlightEscalationRefused,
    ProcessFlightUnpublishedAsyncRefused,
    ProcessFlightUnpublishedBlockingRefused,
    ProcessFlightBackendDropRefused,
    ProcessFlightOwnerAttachFailed {
        owner_key_fingerprint: i64,
        supervised_lock_poisoned: bool,
    },
    ProcessFlightOwnerDetachFailed {
        owner_key_fingerprint: i64,
        supervised_lock_poisoned: bool,
    },
    /// The agent acknowledged the `session/close` sent for one agent session
    /// of a released bridge session. Like the three outcomes below it is
    /// emitted per agent session and correlates through the bridge session's
    /// owner fingerprint; neither session id is traced.
    SessionCloseAcknowledged {
        owner_key_fingerprint: i64,
    },
    /// The agent answered `session/close` with a JSON-RPC error, or the
    /// request failed on a connection that was still usable.
    SessionCloseRejected {
        owner_key_fingerprint: i64,
        rpc_code: i64,
    },
    /// No answer to `session/close` arrived within one cancel grace of that
    /// close being sent.
    SessionCloseUnanswered {
        owner_key_fingerprint: i64,
    },
    /// The bridge's own teardown ended a `session/close`. With
    /// `connection_unavailable`, the connection was fenced: before the close
    /// could be sent (the adapter is being torn down and takes the session
    /// with it), or, when `sent`, before any answer. Time alone never leaves
    /// a known agent session unsent. Unsent on a usable connection is
    /// therefore not a close at all: a release whose wait for a mint still in
    /// flight ran out emits it once for that mint, whose id is not yet
    /// known; the mint closes what it minted when it settles, and that close
    /// is traced as an outcome of its own.
    SessionCloseAbandoned {
        owner_key_fingerprint: i64,
        sent: bool,
        connection_unavailable: bool,
    },
    /// The adapter accepted the `/rename` that names a newly minted agent
    /// session, on a connection nobody had fenced by the time the answer
    /// arrived. Like the four outcomes below it is emitted once per mint and
    /// correlates through the bridge session's owner fingerprint; neither the
    /// session id nor the name is traced.
    SessionRenameAcknowledged {
        owner_key_fingerprint: i64,
    },
    /// The adapter answered the rename with a JSON-RPC error, or the request
    /// failed on a connection nobody had fenced, as it does when the adapter
    /// dies.
    SessionRenameRejected {
        owner_key_fingerprint: i64,
        rpc_code: i64,
    },
    /// No answer to the rename arrived within its bound, on a connection that
    /// was still usable. The mint published the session all the same, while
    /// the adapter may still be handling the request.
    SessionRenameUnanswered {
        owner_key_fingerprint: i64,
    },
    /// The connection was fenced while the rename waited for its answer,
    /// whether that answer then turned out to be success, an error or none.
    SessionRenameInterrupted {
        owner_key_fingerprint: i64,
    },
    /// The connection was already fenced when the mint reached the rename,
    /// so none was sent.
    SessionRenameSkipped {
        owner_key_fingerprint: i64,
    },
}

impl AcpTraceEvent {
    fn bounded_count(count: usize) -> u16 {
        u16::try_from(count).unwrap_or(u16::MAX)
    }

    /// Correlate an owner-failure trace with its actual journal owner without
    /// admitting the unbounded, caller-controlled session text into tracing.
    fn owner_key_fingerprint(owner_key: &str) -> i64 {
        let digest = Sha256HexV1::digest(owner_key.as_bytes());
        let prefix = &digest.as_str()[..16];
        u64::from_str_radix(prefix, 16).expect("SHA-256 prefix is hexadecimal") as i64
    }

    fn emit(self) {
        match self {
            Self::ModelOptionsMissing => tracing::warn!(
                event = "acp.model_options_missing",
                "ACP lifecycle metadata"
            ),
            Self::EffortBelowMinimum { advertised_count } => tracing::warn!(
                event = "acp.effort_below_minimum",
                advertised_count,
                "ACP lifecycle metadata"
            ),
            Self::EffortOptionMissing => tracing::warn!(
                event = "acp.effort_option_missing",
                "ACP lifecycle metadata"
            ),
            Self::MintEffortDropped { advertised_count } => tracing::warn!(
                event = "acp.mint_effort_dropped",
                advertised_count,
                "ACP lifecycle metadata"
            ),
            Self::ConfigResolved {
                effort_applied,
                fell_back,
            } => tracing::info!(
                event = "acp.config_resolved",
                effort_applied,
                fell_back,
                "ACP lifecycle metadata"
            ),
            Self::EffortFallback => {
                tracing::warn!(event = "acp.effort_fallback", "ACP lifecycle metadata")
            }
            Self::EffortRequestRejected { rpc_code } => tracing::warn!(
                event = "acp.effort_request_rejected",
                rpc_code,
                "ACP lifecycle metadata"
            ),
            Self::EffortWalkdownExhausted { rpc_code } => tracing::warn!(
                event = "acp.effort_walkdown_exhausted",
                rpc_code,
                "ACP lifecycle metadata"
            ),
            Self::EffortWalkdownRetry { rpc_code } => tracing::warn!(
                event = "acp.effort_walkdown_retry",
                rpc_code,
                "ACP lifecycle metadata"
            ),
            Self::InitializeFailed => {
                tracing::warn!(event = "acp.initialize_failed", "ACP lifecycle metadata")
            }
            Self::AuthMethodMismatch { advertised_count } => tracing::warn!(
                event = "acp.auth_method_mismatch",
                advertised_count,
                "ACP lifecycle metadata"
            ),
            Self::PreAuthenticated { advertised_count } => tracing::debug!(
                event = "acp.pre_authenticated",
                advertised_count,
                "ACP lifecycle metadata"
            ),
            Self::SessionCreateFailed => tracing::warn!(
                event = "acp.session_create_failed",
                "ACP lifecycle metadata"
            ),
            Self::DiscoverySessionCreateFailed => tracing::warn!(
                event = "acp.discovery_session_create_failed",
                "ACP lifecycle metadata"
            ),
            Self::PromptFailed => {
                tracing::warn!(event = "acp.prompt_failed", "ACP lifecycle metadata")
            }
            Self::WarmConfigNotAdvertised => tracing::warn!(
                event = "acp.warm_config_not_advertised",
                "ACP lifecycle metadata"
            ),
            Self::WarmConfigRejected => {
                tracing::warn!(event = "acp.warm_config_rejected", "ACP lifecycle metadata")
            }
            Self::PostTerminalControlFrameDropped => tracing::warn!(
                event = "acp.post_terminal_control_frame_dropped",
                "ACP lifecycle metadata"
            ),
            Self::LivenessToolSetOverflow => tracing::warn!(
                event = "acp.liveness_tool_set_overflow",
                "ACP lifecycle metadata"
            ),
            Self::PromptStartRecordsDetached => tracing::warn!(
                event = "acp.prompt.start_records_detached",
                "ACP lifecycle metadata"
            ),
            Self::DetachedStartRecordsRecorded => tracing::debug!(
                event = "acp.prompt.detached_start_records_recorded",
                "ACP lifecycle metadata"
            ),
            Self::DetachedStartRecordsRefused => tracing::warn!(
                event = "acp.prompt.detached_start_records_refused",
                "ACP lifecycle metadata"
            ),
            Self::DetachedStartRecordsAbandoned => tracing::warn!(
                event = "acp.prompt.detached_start_records_abandoned",
                "ACP lifecycle metadata"
            ),
            Self::ProcessFlightEscalationSettled => tracing::debug!(
                event = "acp.process_flight_escalation_settled",
                "ACP lifecycle metadata"
            ),
            Self::ProcessFlightEscalationRefused => tracing::error!(
                event = "acp.process_flight_escalation_refused",
                "ACP lifecycle metadata"
            ),
            Self::ProcessFlightUnpublishedAsyncRefused => tracing::error!(
                event = "acp.process_flight_unpublished_async_refused",
                "ACP lifecycle metadata"
            ),
            Self::ProcessFlightUnpublishedBlockingRefused => tracing::error!(
                event = "acp.process_flight_unpublished_blocking_refused",
                "ACP lifecycle metadata"
            ),
            Self::ProcessFlightBackendDropRefused => tracing::error!(
                event = "acp.process_flight_backend_drop_refused",
                "ACP lifecycle metadata"
            ),
            Self::ProcessFlightOwnerAttachFailed {
                owner_key_fingerprint,
                supervised_lock_poisoned,
            } => tracing::error!(
                event = "acp.process_flight_owner_attach_failed",
                owner_key_fingerprint,
                supervised_lock_poisoned,
                "ACP lifecycle metadata"
            ),
            Self::ProcessFlightOwnerDetachFailed {
                owner_key_fingerprint,
                supervised_lock_poisoned,
            } => tracing::error!(
                event = "acp.process_flight_owner_detach_failed",
                owner_key_fingerprint,
                supervised_lock_poisoned,
                "ACP lifecycle metadata"
            ),
            Self::SessionCloseAcknowledged {
                owner_key_fingerprint,
            } => tracing::debug!(
                event = "acp.session_close_acknowledged",
                owner_key_fingerprint,
                "ACP lifecycle metadata"
            ),
            Self::SessionCloseRejected {
                owner_key_fingerprint,
                rpc_code,
            } => tracing::warn!(
                event = "acp.session_close_rejected",
                owner_key_fingerprint,
                rpc_code,
                "ACP lifecycle metadata"
            ),
            Self::SessionCloseUnanswered {
                owner_key_fingerprint,
            } => tracing::warn!(
                event = "acp.session_close_unanswered",
                owner_key_fingerprint,
                "ACP lifecycle metadata"
            ),
            Self::SessionCloseAbandoned {
                owner_key_fingerprint,
                sent,
                connection_unavailable,
            } => tracing::debug!(
                event = "acp.session_close_abandoned",
                owner_key_fingerprint,
                sent,
                connection_unavailable,
                "ACP lifecycle metadata"
            ),
            Self::SessionRenameAcknowledged {
                owner_key_fingerprint,
            } => tracing::debug!(
                event = "acp.session_rename_acknowledged",
                owner_key_fingerprint,
                "ACP lifecycle metadata"
            ),
            Self::SessionRenameRejected {
                owner_key_fingerprint,
                rpc_code,
            } => tracing::warn!(
                event = "acp.session_rename_rejected",
                owner_key_fingerprint,
                rpc_code,
                "ACP lifecycle metadata"
            ),
            Self::SessionRenameUnanswered {
                owner_key_fingerprint,
            } => tracing::warn!(
                event = "acp.session_rename_unanswered",
                owner_key_fingerprint,
                "ACP lifecycle metadata"
            ),
            Self::SessionRenameInterrupted {
                owner_key_fingerprint,
            } => tracing::warn!(
                event = "acp.session_rename_interrupted",
                owner_key_fingerprint,
                "ACP lifecycle metadata"
            ),
            Self::SessionRenameSkipped {
                owner_key_fingerprint,
            } => tracing::debug!(
                event = "acp.session_rename_skipped",
                owner_key_fingerprint,
                "ACP lifecycle metadata"
            ),
        }
    }
}

/// Attempt-owned production route for one protected ACP process generation.
///
/// Cloning this route preserves the exact attempt object, and therefore its one
/// registry and durable journal, while allowing constructor-specific config clones.
#[derive(Clone)]
pub struct AcpProcessFlightRouteV3 {
    attempt: Arc<DurableProcessFlightAttemptV3>,
    generation: String,
    owner: ResourceFlightOwnerV1,
}

impl AcpProcessFlightRouteV3 {
    /// Bind one ACP process generation to the attempt-scoped durable registry
    /// and journal created by `AutomaticR2f1b` admission.
    #[must_use]
    pub fn new(
        attempt: Arc<DurableProcessFlightAttemptV3>,
        generation: impl Into<String>,
        owner: ResourceFlightOwnerV1,
    ) -> Self {
        Self {
            attempt,
            generation: generation.into(),
            owner,
        }
    }
}

impl std::fmt::Debug for AcpProcessFlightRouteV3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpProcessFlightRouteV3")
            .finish_non_exhaustive()
    }
}

/// Adapter identity comes from the executable selected for this connection,
/// independently of any requested model or provider error prose.
fn is_opencode_adapter(command: &str) -> bool {
    std::path::Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        == Some("opencode")
}

fn classify_prompt_provider_error(
    opencode_adapter: bool,
    effective_model: Option<&str>,
    error: &AcpError,
) -> ProviderEvidence {
    let evidence = classify_acp_error_data(
        error.code == ErrorCode::AUTH_REQUIRED,
        error.data.as_ref(),
        diagnostic_timestamp_ms(),
    );
    // -32099 is the adapter's generic server error. Every other ACP code and
    // any data (including empty, malformed or conflicting data) is structured
    // evidence and cannot be overridden by prose.
    if opencode_adapter
        && effective_model.is_some_and(|model| model.starts_with("opencode-go/"))
        && error.code == ErrorCode::new(-32_099)
        && error.data.is_none()
    {
        classify_opencode_go_region_message(AcpProviderProvenance::OpenCodeGo, &error.message)
            .unwrap_or(evidence)
    } else {
        evidence
    }
}

/// Static configuration for an ACP agent connection.
///
/// `mode` drives a HARD `session/set_mode` after each `session/new` (a rejected
/// mode fails session setup); `model` validates and applies the advertised model
/// config option (a bad pin fails session setup).
/// `auth_method` optionally pins which advertised auth method `connect` uses;
/// `pre_authenticated` skips that request when credentials are already ambient.
#[derive(Debug, Clone)]
pub struct AcpConfig {
    /// Registry id of the agent this config belongs to, used in operator-facing diagnostics.
    pub agent_id: String,
    /// The configured inner ACP executable. This remains the adapter provenance
    /// when a sandbox composes the executable behind a runtime such as Docker.
    /// Direct spawn callers may leave it unset, in which case `spawn` records
    /// its program as the inner executable for backwards compatibility.
    pub adapter_command: Option<String>,
    /// Absolute working directory the agent runs sessions in. The guarded host-fallback seam uses an
    /// OS object-addressed absolute path after the child process cwd is descriptor-pinned.
    pub cwd: PathBuf,
    /// Optional model id to request via advertised `session/set_config_option`.
    pub model: Option<String>,
    /// Optional mode id to request via `session/set_mode` (hard error if rejected).
    pub mode: Option<String>,
    /// Optional auth-method id to use for `authenticate`. When `None`, `connect`
    /// prefers ChatGPT-style methods (`chat-gpt`, then legacy `chatgpt`) and
    /// otherwise uses the first method the agent advertised at `initialize` (if any).
    pub auth_method: Option<String>,
    /// Skip the ACP `authenticate` request because the launched agent already has
    /// ambient credentials (for example, a mounted Codex `auth.json`). Mutually
    /// exclusive with `auth_method`.
    pub pre_authenticated: bool,
    /// Bound on the `initialize` handshake (transport connect + response).
    /// Defaults to [`DEFAULT_HANDSHAKE_TIMEOUT`]; on elapse `connect`/`spawn`
    /// return `BridgeError::AgentCrashed` rather than hanging. Task 6 surfaces
    /// this as a clear handshake-timeout error to the caller.
    pub handshake_timeout: std::time::Duration,
    /// Bound on how long a `cancel` (or an early stream-drop) waits for the
    /// agent to honor `session/cancel` and return its terminal result before we
    /// escalate by terminating the agent process. Defaults to
    /// [`DEFAULT_CANCEL_GRACE`]; tests override it to a short value to assert the
    /// hung-agent escalation deterministically without hanging the suite.
    pub cancel_grace: std::time::Duration,
    /// Name each agent session the backend mints, by sending the adapter's
    /// own slash command `/rename <name>` as a `session/prompt` once, as the
    /// last setup step of the mint and before the session id is published.
    /// `codex-acp` answers it locally, without a model turn, and then skips
    /// the title-generation thread it otherwise starts after the session's
    /// first turn: a thread the bridge has no id for and cannot close, whose
    /// MCP server processes live until the adapter exits.
    ///
    /// Best effort and one attempt: a rename that is refused, unanswered or
    /// cut off never fails the mint, and whatever comes of it the same
    /// session is published as it would be without the step. The backend
    /// keeps no state for the rename once the mint has moved on. Until the
    /// exchange has ended, answered or at its bound, the id is unpublished
    /// and has no update route, so what the adapter sends for the session
    /// reaches no turn. Only what it sends late, for a rename it left
    /// unanswered past the bound, can reach the session's first turn. Off by
    /// default, and only for `codex-acp`: any other adapter would hand the
    /// text to its model as a real prompt.
    pub rename_new_sessions: bool,
    /// Bound on the wait for that rename's answer. Defaults to
    /// [`DEFAULT_RENAME_TIMEOUT`]; tests override it to a short value to
    /// assert the unanswered case without waiting the default out.
    pub rename_timeout: std::time::Duration,
    /// One deadline for a fork's own setup, counted once it holds the sibling-fork queue: the
    /// adapter's answer to `session/fork` and the target's mode, model and effort configuration.
    /// The wait behind earlier siblings is not counted, so a burst of healthy forks never times out
    /// for queueing alone; a stalled sibling holds the queue for at most its own deadline.
    /// On elapse the source's turn lock and the sibling-fork queue are freed, any agent session the
    /// adapter returned is released with the target (closed with `session/close` when the adapter
    /// advertises it), and the fork is refused with
    /// `fork_timeout`. Defaults to [`DEFAULT_FORK_TIMEOUT`]; tests override it to a short value.
    /// Ordinary mints use the same budget for mode, model and effort after session/new.
    pub fork_timeout: std::time::Duration,
    /// Reaper for a containerized agent's `docker run` container (`:ro` sandbox). `None` for local-process
    /// and in-process (test) backends — reaping is then a no-op.
    pub container: Option<ContainerReap>,
    /// MCP servers to offer via the ACP `session/new` `mcpServers` param (ADR-0028). Populated ONLY for
    /// `McpDelivery::Acp` agents (claude); `{cwd}` in args/env is substituted per session at mint.
    /// Codex/kiro native delivery leaves this empty (they ignore the param).
    pub mcp: Vec<bridge_core::mcp::McpServerSpec>,
    /// Non-secret names of ambient source variables whose resolved values are
    /// carried only in typed MCP delivery. The adapter/runtime child must not
    /// inherit these variables as a second, unbound delivery channel.
    pub child_env_remove: Vec<String>,
    /// Optional per-turn watchdog. `None` disables watchdog behavior.
    pub watchdog: Option<bridge_core::domain::WatchdogConfig>,
    /// The agent's `[agents.liveness]` defaults. Every turn runs under a silence cutoff and a
    /// turn work cutoff resolved from the turn's request, then this, then the built-in
    /// defaults; `None` here inherits the built-in defaults.
    pub liveness: Option<bridge_core::domain::AgentLivenessConfig>,
    /// The process's heartbeat board. A turn whose liveness request names an observer key is
    /// registered on it for as long as it runs; `None` registers nothing.
    pub liveness_board: Option<Arc<TurnLivenessBoard>>,
    /// Attempt-owned protected process route. Slice 4 supplies this only after
    /// `AutomaticR2f1b` admission succeeds; `None` preserves V2 behavior.
    pub process_flight_route_v3: Option<AcpProcessFlightRouteV3>,
    /// Exact credential values the bridge already possesses and must remove
    /// from lifecycle causes and process stderr before either is retained.
    /// `Debug` reports only a count; values are never rendered.
    pub diagnostic_redactor: DiagnosticRedactor,
    pub prefix_attestation_transport: PrefixAttestationTransport,
}

/// Reaper configuration for a containerized (`:ro` sandbox) agent. The public
/// fields intentionally retain the original source-compatible literal shape;
/// [`AcpBackend`] converts legacy injections to a private shared controller.
#[derive(Clone)]
pub struct ContainerReap {
    pub runtime: String,
    pub name: String,
    pub reap_fn: ReapFn,
}

impl ContainerReap {
    /// Compatibility adapter for existing injected fire-and-forget reapers.
    pub fn from_legacy(
        runtime: impl Into<String>,
        name: impl Into<String>,
        reap_fn: ReapFn,
    ) -> Self {
        Self {
            runtime: runtime.into(),
            name: name.into(),
            reap_fn,
        }
    }

    /// Source-compatible production configuration. The bridge binary supplies
    /// a typed [`ReapController`] alongside this value when it needs to report
    /// the bounded runtime result; external legacy callers keep best-effort
    /// behavior through `reap_fn`.
    pub fn production(runtime: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            runtime: runtime.into(),
            name: name.into(),
            reap_fn: production_reap_fn(),
        }
    }

    /// Build the typed production flight for bridge-owned spawn paths.
    #[doc(hidden)]
    pub fn production_controller(&self) -> ReapController {
        ReapController::production(self.runtime.clone(), self.name.clone())
    }

    fn legacy_controller(&self) -> ReapController {
        ReapController::from_legacy(
            self.runtime.clone(),
            self.name.clone(),
            Arc::clone(&self.reap_fn),
        )
    }
}

impl std::fmt::Debug for ContainerReap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContainerReap")
            .field("runtime", &self.runtime)
            .field("name", &self.name)
            .field("reap_fn", &"<fn>")
            .finish()
    }
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            agent_id: String::new(),
            adapter_command: None,
            cwd: PathBuf::from("."),
            model: None,
            mode: None,
            auth_method: None,
            pre_authenticated: false,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            cancel_grace: DEFAULT_CANCEL_GRACE,
            rename_new_sessions: false,
            rename_timeout: DEFAULT_RENAME_TIMEOUT,
            fork_timeout: DEFAULT_FORK_TIMEOUT,
            container: None,
            mcp: Vec::new(),
            child_env_remove: Vec::new(),
            watchdog: None,
            liveness: None,
            liveness_board: None,
            process_flight_route_v3: None,
            diagnostic_redactor: DiagnosticRedactor::default(),
            prefix_attestation_transport: PrefixAttestationTransport::Unsupported,
        }
    }
}

// ── Default permission policy ────────────────────────────────────────────────
//
// Reverse `session/request_permission` requests are decided by a `PolicyEngine`
// (injected — see `AcpBackend::policy` / `with_policy`). The deployed 3a policy
// is auto-approve. So the backend defaults to this internal auto-approve impl
// when no policy is injected, keeping every existing `connect`/`spawn`/`from_child`
// call site (main + the e2es) source-compatible. `with_policy` overrides it.
//
// `decide` is the `bridge_core::ports::PolicyEngine` SYNC contract: `Approve`
// means grant; the auto-approver never denies. (A real `bridge_policy::AutoPolicy`
// denies INTERACTIVE asks; here we model the agent tool-call permission as
// non-interactive auto-grant, which Task 6's `main` can override by threading a
// concrete `PolicyEngine` through `with_policy`.)
struct AutoApprovePolicy;

impl PolicyEngine for AutoApprovePolicy {
    fn decide(
        &self,
        _req: &PermissionRequest,
        _ctx: &SessionContext,
    ) -> Result<PermissionDecision, BridgeError> {
        Ok(PermissionDecision::Approve)
    }
}

/// Register `method_not_found` reject handlers for a set of UNSUPPORTED inbound
/// request types onto a `Client` connection builder, returning the extended
/// builder. See the `fs/terminal UNSUPPORTED` note in [`AcpBackend::connect`] for
/// WHY explicit handlers are required (this SDK does NOT auto-reply to an
/// unregistered method — it drops it, hanging the agent's `block_task`).
///
/// Each generated handler is trivial + synchronous (responds immediately, no
/// await), so it never stalls the dispatch loop. Returning the `respond` error
/// (if the peer is gone) up out of the handler is fine: a lost reply to an
/// unsupported request is not a connection-fatal condition the SDK escalates here.
macro_rules! reject_unsupported {
    ($builder:expr; $( $req:ty => $resp:ty ),+ $(,)?) => {{
        let b = $builder;
        $(
            let b = b.on_receive_request(
                move |_req: $req,
                      responder: agent_client_protocol::v1::Responder<$resp>,
                      _cx: ConnectionTo<Agent>| async move {
                    responder.respond_with_error(agent_client_protocol::Error::method_not_found())
                },
                agent_client_protocol::on_receive_request!(),
            );
        )+
        b
    }};
}

fn parse_canonical_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || (raw.len() > 1 && raw.starts_with('0')) {
        return None;
    }
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn parse_sha256_hex(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 64
        || !raw
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    let mut out = [0_u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let start = idx * 2;
        *slot = u8::from_str_radix(&raw[start..start + 2], 16).ok()?;
    }
    Some(out)
}

fn terminal_evidence_capability_from_initialize(
    response: &InitializeResponse,
) -> EvidenceCapability {
    let Ok(value) = serde_json::to_value(response) else {
        return EvidenceCapability::Unsupported;
    };
    let advertisement = [
        value.get("_meta"),
        value
            .get("agentCapabilities")
            .and_then(|value| value.get("_meta")),
    ]
    .into_iter()
    .flatten()
    .filter_map(serde_json::Value::as_object)
    .find_map(|meta| meta.get(TURN_EVIDENCE_VERSION));
    match advertisement {
        None => EvidenceCapability::Unsupported,
        Some(value)
            if value == &serde_json::Value::Bool(true)
                || value.as_str() == Some("v1")
                || value.as_u64() == Some(1) =>
        {
            EvidenceCapability::V1
        }
        Some(_) => EvidenceCapability::MalformedAdvertisement,
    }
}

fn no_attestation_reason_from_wire(raw: &str) -> Option<NoAttestationReason> {
    Some(match raw {
        "sanitization_not_requested" => NoAttestationReason::SanitizationNotRequested,
        "turn_missing_deliverable_boundary" => NoAttestationReason::TurnMissingDeliverableBoundary,
        "turn_ended_without_deliverable" => NoAttestationReason::TurnEndedWithoutDeliverable,
        "multiple_commit_markers" => NoAttestationReason::MultipleCommitMarkers,
        _ => return None,
    })
}

// ── Streaming routing registry ───────────────────────────────────────────────
//
// `session/update` notifications are delivered by the SDK on its event-loop
// task: a notification handler registered on the `Client.v1()`. That
// handler runs INSIDE the loop, so it MUST NOT call `cx` / block — it may only
// forward. We route each turn's chunks to its driver via an mpsc keyed by the
// agent session id.
//
// The lock is a plain `std::sync::Mutex` (NOT the async `tokio::Mutex`): the
// handler only does a `get` + non-blocking `send` under it, never awaits while
// holding it, so a non-async lock is correct and avoids `.await` in the handler.
type UpdateSender = mpsc::UnboundedSender<TurnEvent>;
type UpdateRegistry = Arc<StdMutex<HashMap<AgentSessionId, TurnRoute>>>;
type EvidenceTombstoneKey = (AgentSessionId, String);
type EvidenceTombstones = Arc<StdMutex<HashMap<EvidenceTombstoneKey, EvidenceTombstone>>>;

#[derive(Clone)]
struct EvidenceTombstone {
    binding: TurnEvidenceBinding,
    sink: Arc<dyn TerminalEvidenceSink>,
}

const MAX_EVIDENCE_TOMBSTONES: usize = 64;

fn install_terminal_tombstone(
    tombstones: &mut HashMap<EvidenceTombstoneKey, EvidenceTombstone>,
    session_id: AgentSessionId,
    binding: TurnEvidenceBinding,
    sink: Arc<dyn TerminalEvidenceSink>,
) -> bool {
    let key = (session_id, binding.turn_id.clone());
    if !tombstones.contains_key(&key) && tombstones.len() >= MAX_EVIDENCE_TOMBSTONES {
        if let Some(expired) = tombstones.keys().next().cloned() {
            tombstones.remove(&expired);
        }
    }
    tombstones.insert(key, EvidenceTombstone { binding, sink });
    true
}

fn matching_terminal_tombstone(
    tombstones: &HashMap<EvidenceTombstoneKey, EvidenceTombstone>,
    session_id: &AgentSessionId,
    notification: &SessionNotification,
) -> Option<(
    Arc<dyn TerminalEvidenceSink>,
    Result<TurnEvidenceEnvelope, EvidenceCompleteness>,
)> {
    tombstones
        .iter()
        .filter(|((candidate_session, _), _)| candidate_session == session_id)
        .find_map(|(_, tombstone)| {
            AcpBackend::parse_terminal_evidence_notification(notification, &tombstone.binding)
                .map(|parsed| (Arc::clone(&tombstone.sink), parsed))
        })
}

struct TurnRoute {
    tx: UpdateSender,
    watch: Arc<TurnWatch>,
    // Task 6 consumes this from the reverse permission handler; Task 5 only
    // threads it onto the live route.
    #[allow(dead_code)]
    turn_meta: Option<TurnMeta>,
    cancelled: Arc<AtomicBool>,
    /// True only while the accepted agent turn can still require escalation.
    /// The terminal driver and cancel watcher race on this bit so a slow
    /// post-response observer cannot be mistaken for live agent work.
    active: Arc<AtomicBool>,
    prefix_attestation: Option<PrefixTurnState>,
    activity: Arc<TurnProgress>,
    terminal_evidence: Option<Arc<dyn TerminalEvidenceSink>>,
}

/// The prompt turns live on one connection. A turn counts from before its route is admitted
/// until its driver, once the turn has ended, has observed the agent process; a turn refused
/// before its prompt is installed stops counting when it is refused. A liveness escalation
/// that would cut other turns short waits on it before terminating the shared process.
#[derive(Clone)]
struct LiveTurns(Arc<watch::Sender<usize>>);

impl Default for LiveTurns {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(0)))
    }
}

impl LiveTurns {
    fn enter(&self) -> LiveTurn {
        self.0.send_modify(|count| *count += 1);
        LiveTurn(Arc::clone(&self.0))
    }

    fn count(&self) -> usize {
        *self.0.borrow()
    }

    /// Resolves once no turn is live.
    async fn drained(&self) {
        let _ = self.0.subscribe().wait_for(|count| *count == 0).await;
    }
}

/// One turn's count in [`LiveTurns`], released on drop.
struct LiveTurn(Arc<watch::Sender<usize>>);

impl Drop for LiveTurn {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

struct TurnProgress {
    recorder: Arc<dyn AttemptRecorder>,
    message_advance: AtomicU64,
    thought_advance: AtomicU64,
    usage_components: StdMutex<[u64; 8]>,
    tool_transitions: AtomicU64,
    tool_states: StdMutex<HashMap<String, String>>,
}

impl TurnProgress {
    fn new(recorder: Arc<dyn AttemptRecorder>) -> Self {
        Self {
            recorder,
            message_advance: AtomicU64::new(0),
            thought_advance: AtomicU64::new(0),
            usage_components: StdMutex::new([0; 8]),
            tool_transitions: AtomicU64::new(0),
            tool_states: StdMutex::new(HashMap::new()),
        }
    }

    fn add(&self, slot: &AtomicU64, phase: AttemptPhase, reason: ActivityReason, amount: u64) {
        // Overflow is sticky and explicit: a wrapped local counter would turn
        // later genuine increments into small stale advances, so the counter
        // saturates and the attempt tally is marked incomplete instead.
        let advance = match slot.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(amount)
        }) {
            Ok(prior) => prior.saturating_add(amount),
            Err(_) => {
                slot.store(u64::MAX, Ordering::Relaxed);
                self.recorder.mark_overflowed();
                u64::MAX
            }
        };
        let _ = self.recorder.record(phase, reason, advance);
    }

    fn message(&self, amount: usize) {
        self.add(
            &self.message_advance,
            AttemptPhase::Provider,
            ActivityReason::MessageDelta,
            u64::try_from(amount).unwrap_or(u64::MAX),
        );
    }

    fn thought(&self, amount: usize) {
        self.add(
            &self.thought_advance,
            AttemptPhase::Provider,
            ActivityReason::ThoughtDelta,
            u64::try_from(amount).unwrap_or(u64::MAX),
        );
    }

    fn usage(&self, usage: &bridge_core::orch::UsageSnapshot) {
        let incoming = [
            usage.used.unwrap_or(0),
            usage.size.unwrap_or(0),
            usage
                .terminal
                .as_ref()
                .map_or(0, |value| value.total_tokens),
            usage
                .terminal
                .as_ref()
                .and_then(|value| value.input_tokens)
                .unwrap_or(0),
            usage
                .terminal
                .as_ref()
                .and_then(|value| value.output_tokens)
                .unwrap_or(0),
            usage
                .terminal
                .as_ref()
                .and_then(|value| value.thought_tokens)
                .unwrap_or(0),
            usage
                .terminal
                .as_ref()
                .and_then(|value| value.cached_read_tokens)
                .unwrap_or(0),
            usage
                .terminal
                .as_ref()
                .and_then(|value| value.cached_write_tokens)
                .unwrap_or(0),
        ];
        let advance = self.usage_components.lock().map_or(0, |mut high_water| {
            for (current, proposed) in high_water.iter_mut().zip(incoming) {
                *current = (*current).max(proposed);
            }
            // Component summation uses checked arithmetic: an overflowed sum
            // saturates and marks the attempt tally explicitly incomplete so
            // it can never silently absorb a later genuine increment.
            let mut sum = 0_u64;
            for value in high_water.iter() {
                match sum.checked_add(*value) {
                    Some(next) => sum = next,
                    None => {
                        self.recorder.mark_overflowed();
                        sum = u64::MAX;
                        break;
                    }
                }
            }
            sum
        });
        let _ = self.recorder.record(
            AttemptPhase::Provider,
            ActivityReason::UsageHighWater,
            advance,
        );
    }

    fn tool_transition(&self, kind: &OrchEventKind) {
        const MAX_TRACKED_TOOLS: usize = 64;
        let (tool_call_id, status) = match kind {
            OrchEventKind::ToolCall {
                tool_call_id,
                status,
                ..
            } => (tool_call_id, Some(status)),
            OrchEventKind::ToolCallUpdate {
                tool_call_id,
                status,
                ..
            } => (tool_call_id, status.as_ref()),
            _ => return,
        };
        let changed = status.is_some_and(|status| {
            self.tool_states.lock().is_ok_and(|mut states| {
                if states
                    .get(tool_call_id)
                    .is_some_and(|prior| prior == status)
                {
                    return false;
                }
                if states.contains_key(tool_call_id) || states.len() < MAX_TRACKED_TOOLS {
                    states.insert(tool_call_id.clone(), status.clone());
                    true
                } else {
                    false
                }
            })
        });
        let advance = if changed {
            self.tool_transitions.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            self.tool_transitions.load(Ordering::Relaxed)
        };
        let _ = self
            .recorder
            .record(AttemptPhase::Tool, ActivityReason::ToolTransition, advance);
    }
}

const OWNED_CHILD_OUTPUT_SAMPLE_INTERVAL: Duration = Duration::from_millis(25);

fn record_owned_child_output(
    progress: &TurnProgress,
    ring: &ProcessStderrRing,
    cursor: ProcessStderrCursor,
    observed_byte_count: &mut u64,
) {
    let byte_count = ring.metadata_since(cursor).byte_count();
    if byte_count > *observed_byte_count {
        *observed_byte_count = byte_count;
        let _ = progress.recorder.record(
            AttemptPhase::Adapter,
            ActivityReason::OwnedChildOutput,
            byte_count,
        );
    }
}

fn spawn_owned_child_output_sampler(
    progress: Arc<TurnProgress>,
    ring: ProcessStderrRing,
    cursor: ProcessStderrCursor,
) -> oneshot::Sender<()> {
    let (done_tx, mut done_rx) = oneshot::channel();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(OWNED_CHILD_OUTPUT_SAMPLE_INTERVAL);
        let mut observed_byte_count = 0;
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => record_owned_child_output(
                    &progress,
                    &ring,
                    cursor,
                    &mut observed_byte_count,
                ),
                _ = &mut done_rx => {
                    record_owned_child_output(
                        &progress,
                        &ring,
                        cursor,
                        &mut observed_byte_count,
                    );
                    return;
                }
            }
        }
    });
    done_tx
}

#[derive(Clone)]
struct PrefixTurnState {
    producer_id: String,
    turn_id: String,
    marker_nonce_hex: String,
    capability: PrefixAttestationCapability,
    observed: Arc<StdMutex<Option<PrefixAttestationStatus>>>,
    notify: Arc<Notify>,
    /// Set once the turn's control channel is drained: the driver unregisters
    /// the update route (under the registry lock, atomically with the last
    /// possible `record_control`) and then closes this flag. After the close,
    /// no control frame for the turn can be recorded, so a missing-control
    /// classification is causal, not clock-based.
    control_closed: Arc<AtomicBool>,
}

/// Operational liveness backstop for callers that demand a terminal status
/// without having drained the control channel first (the production driver
/// always closes the drain before classifying, so it never waits here). The
/// bound's expiry is an operational failure and must NOT be audited as a
/// backend protocol violation: a valid in-flight frame could still arrive.
const PREFIX_CONTROL_DRAIN_BACKSTOP: Duration = Duration::from_millis(250);

impl PrefixTurnState {
    fn new(
        producer_id: String,
        turn_id: String,
        marker_nonce_hex: String,
        capability: PrefixAttestationCapability,
    ) -> Self {
        Self {
            producer_id,
            turn_id,
            marker_nonce_hex,
            capability,
            observed: Arc::new(StdMutex::new(None)),
            notify: Arc::new(Notify::new()),
            control_closed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn record_control(&self, status: PrefixAttestationStatus) {
        if let Ok(mut observed) = self.observed.lock() {
            if observed.is_some() {
                *observed = Some(PrefixAttestationStatus::rejected(
                    self.producer_id.clone(),
                    self.turn_id.clone(),
                    InvalidAttestationReason::DuplicateControlMetadata,
                ));
            } else {
                *observed = Some(status);
            }
        }
        self.notify.notify_waiters();
    }

    fn observed_status(&self) -> Option<PrefixAttestationStatus> {
        self.observed
            .lock()
            .ok()
            .and_then(|observed| observed.clone())
    }

    /// Close the turn's control channel. Call only after the update route was
    /// removed from the registry: route removal and `record_control` are
    /// serialized on the registry lock, so once the route is gone no further
    /// frame can be recorded and the observed state is final.
    fn close_control(&self) {
        self.control_closed.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn control_drained(&self) -> bool {
        self.control_closed.load(Ordering::SeqCst)
    }

    /// Terminal classification, causally dependent on control-frame drain.
    ///
    /// The classification never turns a wall-clock expiry into
    /// `BackendProtocolViolation`: that reason is produced only once the drain
    /// is closed (no in-flight frame can still arrive). Until then the caller
    /// waits for a recorded frame or the drain close; the bounded backstop
    /// exists only so a mis-sequenced caller cannot hang forever, and its
    /// expiry is audited as the operational `ControlDrainTimeout`, never as a
    /// wire violation.
    async fn terminal_status_after_control_quiescence(
        &self,
        requested: bool,
    ) -> PrefixAttestationStatus {
        if requested && self.observed_status().is_none() && !self.control_drained() {
            let wait = async {
                loop {
                    let notified = self.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.observed_status().is_some() || self.control_drained() {
                        return;
                    }
                    notified.await;
                }
            };
            if tokio::time::timeout(PREFIX_CONTROL_DRAIN_BACKSTOP, wait)
                .await
                .is_err()
                && self.observed_status().is_none()
                && !self.control_drained()
            {
                return PrefixAttestationStatus::unavailable(
                    self.producer_id.clone(),
                    self.turn_id.clone(),
                    NoAttestationReason::ControlDrainTimeout,
                );
            }
        }
        self.terminal_status(requested)
    }

    fn terminal_status(&self, requested: bool) -> PrefixAttestationStatus {
        if let Some(status) = self.observed_status() {
            return status;
        }
        if requested {
            let reason = match &self.capability {
                PrefixAttestationCapability::SupportedV1 { .. } => {
                    NoAttestationReason::BackendProtocolViolation
                }
                PrefixAttestationCapability::Unsupported {
                    reason: CapabilityUnavailableReason::ProtocolDowngrade,
                } => NoAttestationReason::ProtocolDowngrade,
                PrefixAttestationCapability::Unsupported { .. } => {
                    NoAttestationReason::BackendDeclaredIncapable
                }
            };
            PrefixAttestationStatus::unavailable(
                self.producer_id.clone(),
                self.turn_id.clone(),
                reason,
            )
        } else {
            PrefixAttestationStatus::unavailable(
                self.producer_id.clone(),
                self.turn_id.clone(),
                NoAttestationReason::SanitizationNotRequested,
            )
        }
    }
}

/// Derive the terminal-audit `requested` flag and the per-turn prefix state
/// from the configured turn metadata (MAJOR 4 fix): `requested` follows the
/// node's ORIGINAL §6 mode, never the collapsed transport request, so an
/// enabled node on an incapable backend audits with the backend's real
/// incapability reason (`backend_declared_incapable` / `protocol_downgrade`)
/// instead of masquerading as `sanitization_not_requested`. Both request arms
/// carry the backend's RESOLVED capability for the same reason. An enabled
/// mode with a supported capability always mints an enabled request upstream
/// (`prefix_attestation_request_for_capability`), so `Disabled` + enabled mode
/// implies the backend could not honor the request.
fn prefix_turn_state_for_meta(
    meta: &TurnMeta,
    producer_id: &str,
    capability: &PrefixAttestationCapability,
) -> (bool, PrefixTurnState) {
    let requested = meta.requested_mode == HarvestSanitizationMode::AttestedPrefixV1;
    let marker_nonce_hex = match &meta.prefix_attestation_request {
        PrefixAttestationRequest::CodexCommitMarkerV1 { marker_nonce } => nonce_hex(marker_nonce),
        PrefixAttestationRequest::Disabled => String::new(),
    };
    let state = PrefixTurnState::new(
        producer_id.to_string(),
        meta.turn_id.as_str().to_string(),
        marker_nonce_hex,
        capability.clone(),
    );
    (requested, state)
}

/// One turn's liveness. Every turn has one: the silence cutoff and the turn work cutoff live in
/// the pure tracker, and the legacy `[agents.watchdog]` keeps its own activity anchor so its
/// semantics are exactly what they were before the tracker existed.
struct TurnWatch {
    turn_start: tokio::time::Instant,
    /// Legacy watchdog anchor: `elapsed_ms + 1` of the last notification or permission request,
    /// `0` for none. Every frame bumps it, whatever it carries.
    last_activity_ms: AtomicU64,
    liveness: StdMutex<TurnLivenessTracker>,
    /// Raised on every paused→unpaused transition, so the timer recomputes the silence deadline
    /// it could not know while the clock was paused.
    unpaused: Notify,
}

fn bump_activity(w: &TurnWatch) {
    w.last_activity_ms.store(
        w.turn_start.elapsed().as_millis() as u64 + 1,
        Ordering::Relaxed,
    );
}

/// Map an ACP tool call status for the tracker; a status it does not know changes nothing.
fn liveness_tool_phase(status: &ToolCallStatus) -> Option<ToolCallPhaseV1> {
    match status {
        ToolCallStatus::Pending => Some(ToolCallPhaseV1::Pending),
        ToolCallStatus::InProgress => Some(ToolCallPhaseV1::InProgress),
        ToolCallStatus::Completed => Some(ToolCallPhaseV1::Completed),
        ToolCallStatus::Failed => Some(ToolCallPhaseV1::Failed),
        _ => None,
    }
}

impl TurnWatch {
    fn new(resolved: ResolvedTurnLivenessV1) -> Self {
        Self {
            turn_start: tokio::time::Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            liveness: StdMutex::new(TurnLivenessTracker::new(resolved)),
            unpaused: Notify::new(),
        }
    }

    fn resolved(&self) -> ResolvedTurnLivenessV1 {
        self.tracker().resolved()
    }

    fn tracker(&self) -> std::sync::MutexGuard<'_, TurnLivenessTracker> {
        self.liveness
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.turn_start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn apply(&self, transition: TurnLivenessTransitionV1) {
        if transition.unpaused {
            self.unpaused.notify_one();
        }
        if transition.overflowed {
            AcpTraceEvent::LivenessToolSetOverflow.emit();
        }
    }

    /// Classify one `session/update` by its typed variant. Every variant is activity, except a
    /// usage update whose totals equal the previous usage update's.
    fn observe_update(&self, update: &SessionUpdate) {
        bump_activity(self);
        let usage;
        let activity = match update {
            SessionUpdate::UsageUpdate(update) => {
                usage = UsageTotalsKeyV1::new(
                    update.used,
                    update.size,
                    update
                        .cost
                        .as_ref()
                        .map(|cost| (cost.amount, cost.currency.as_str())),
                );
                TurnActivityV1::Usage(&usage)
            }
            SessionUpdate::ToolCall(tool_call) => TurnActivityV1::Tool(ToolObservationV1 {
                raw_id: &tool_call.tool_call_id.0,
                status: liveness_tool_phase(&tool_call.status),
                title: Some(&tool_call.title),
                kind: Some(AcpBackend::tool_kind_str(&tool_call.kind)),
            }),
            SessionUpdate::ToolCallUpdate(update) => TurnActivityV1::Tool(ToolObservationV1 {
                raw_id: &update.tool_call_id.0,
                status: update.fields.status.as_ref().and_then(liveness_tool_phase),
                title: update.fields.title.as_deref(),
                kind: update.fields.kind.as_ref().map(AcpBackend::tool_kind_str),
            }),
            _ => TurnActivityV1::Update,
        };
        let transition = {
            let mut tracker = self.tracker();
            tracker.observe(self.elapsed_ms(), activity)
        };
        self.apply(transition);
    }

    /// A permission request arrived: count it and pause the clock until the returned guard
    /// drops, on whichever path the request resolves.
    fn permission_arrived(self: &Arc<Self>) -> PendingPermissionGuard {
        bump_activity(self);
        let transition = {
            let mut tracker = self.tracker();
            tracker.permission_arrived(self.elapsed_ms())
        };
        self.apply(transition);
        PendingPermissionGuard {
            watch: Arc::clone(self),
        }
    }

    fn legacy_deadline(
        &self,
        watchdog: &bridge_core::domain::WatchdogConfig,
    ) -> tokio::time::Instant {
        let wall_deadline = self.turn_start + watchdog.hard_wall_clock;
        let la = self.last_activity_ms.load(Ordering::Relaxed);
        let idle_deadline = if la != 0 {
            let la_instant = self.turn_start + Duration::from_millis(la.saturating_sub(1));
            la_instant + watchdog.idle_timeout
        } else {
            wall_deadline
        };
        std::cmp::min(wall_deadline, idle_deadline)
    }

    fn legacy_due(&self, watchdog: &bridge_core::domain::WatchdogConfig) -> bool {
        let la = self.last_activity_ms.load(Ordering::Relaxed);
        let wall_elapsed = self.turn_start.elapsed() >= watchdog.hard_wall_clock;
        let idle_elapsed = if la != 0 {
            let la_instant = self.turn_start + Duration::from_millis(la.saturating_sub(1));
            tokio::time::Instant::now().saturating_duration_since(la_instant)
                >= watchdog.idle_timeout
        } else {
            false
        };
        wall_elapsed || idle_elapsed
    }

    /// The earlier of the work cutoff and the silence cutoff (while the clock runs). `None`
    /// when neither is armed.
    fn liveness_deadline(&self) -> Option<tokio::time::Instant> {
        let (work, silence) = {
            let tracker = self.tracker();
            (tracker.work_due_ms(), tracker.silence_due_ms())
        };
        [work, silence]
            .into_iter()
            .flatten()
            .filter_map(|due_ms| self.turn_start.checked_add(Duration::from_millis(due_ms)))
            .min()
    }

    /// Re-check the bounds under the tracker lock; the cause by the fixed priority. The legacy
    /// watchdog is checked when its own wake was reached (`legacy_woke`), and whenever the work
    /// or silence cutoff is due: its wake was computed earlier, and a first activity since can
    /// have brought its idle bound forward to this instant.
    fn due_cause(
        &self,
        watchdog: Option<&bridge_core::domain::WatchdogConfig>,
        legacy_woke: bool,
    ) -> Option<TurnLivenessCauseV1> {
        let tracker = self.tracker();
        let now_ms = self.elapsed_ms();
        let legacy_checked = legacy_woke || tracker.due_cause(now_ms, false).is_some();
        let legacy_due =
            legacy_checked && watchdog.is_some_and(|watchdog| self.legacy_due(watchdog));
        tracker.due_cause(now_ms, legacy_due)
    }
}

/// A turn's entry on the heartbeat board: its tracker, read at the snapshot's instant.
struct TurnBoardProbe {
    watch: Arc<TurnWatch>,
    agent: String,
}

impl TurnLivenessProbeV1 for TurnBoardProbe {
    fn snapshot(&self) -> TurnLivenessSnapshotV1 {
        let tracker = self.watch.tracker();
        tracker.snapshot(self.watch.elapsed_ms(), &self.agent)
    }
}

/// Holds one pending permission on its turn's clock. Moved into the task that resolves the
/// request, so it is released on every path: an answer, a timeout, a cancel or a drop.
struct PendingPermissionGuard {
    watch: Arc<TurnWatch>,
}

impl Drop for PendingPermissionGuard {
    fn drop(&mut self) {
        let transition = {
            let mut tracker = self.watch.tracker();
            tracker.permission_resolved(self.watch.elapsed_ms())
        };
        self.watch.apply(transition);
    }
}

/// The one timer task of a turn. It sleeps until the earliest armed deadline, wakes early when
/// the clock unpauses, and re-checks under the tracker lock before reporting the due cause.
/// Returns without firing once the driver drops `done`.
///
/// The legacy watchdog keeps the wake schedule it had as its own task: its deadline is
/// recomputed only when that deadline is reached. An unpause, or a wake for the silence or work
/// cutoff that is not yet due, never checks it early; a due cutoff checks it so that it keeps its
/// priority at the same instant.
fn spawn_turn_liveness_timer(
    watch: Arc<TurnWatch>,
    watchdog: Option<bridge_core::domain::WatchdogConfig>,
    fired: oneshot::Sender<TurnLivenessCauseV1>,
    mut done: oneshot::Receiver<()>,
) {
    tokio::spawn(async move {
        let mut legacy_deadline = watchdog
            .as_ref()
            .map(|watchdog| watch.legacy_deadline(watchdog));
        loop {
            let deadline = [legacy_deadline, watch.liveness_deadline()]
                .into_iter()
                .flatten()
                .min();
            tokio::select! {
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = watch.unpaused.notified() => continue,
                _ = &mut done => return,
            }
            let now = tokio::time::Instant::now();
            let legacy_woke = legacy_deadline.is_some_and(|deadline| now >= deadline);
            if let Some(cause) = watch.due_cause(watchdog.as_ref(), legacy_woke) {
                let _ = fired.send(cause);
                return;
            }
            if let Some(watchdog) = watchdog.as_ref().filter(|_| legacy_woke) {
                legacy_deadline = Some(watch.legacy_deadline(watchdog));
            }
        }
    });
}

/// What the notification handler forwards to a turn's driver/stream. Kept
/// minimal: only the variants the bridge models today. Unmodeled
/// `SessionUpdate` variants are dropped by the handler (tolerant reader).
enum TurnEvent {
    /// A streamed chunk of the agent's textual response.
    Text(String),
    /// A streamed assistant chunk explicitly qualified as a final answer.
    FinalAnswer(String),
    /// A streamed context-window usage snapshot (ACP `usage_update`). Non-terminal,
    /// routed exactly like `Text`. [Slice 2]
    Usage(bridge_core::orch::UsageSnapshot),
    /// A rich ACP update routed to the side-channel sink by the stream driver.
    /// This never surfaces as a public [`Update`].
    Rich(bridge_core::orch::OrchEventKind),
    /// The terminal turn result. Pushed by the driver after the `PromptResponse`
    /// arrives, carrying the mapped `Update::Done`. Always the last event on a
    /// turn that the agent COMPLETED (incl. a real `StopReason::Cancelled`).
    Done(Update),
    /// A terminal turn FAILURE: `session/prompt` returned `Err` (agent crash /
    /// transport failure mid-turn). The `unfold` stream maps this to a terminal
    /// `Err` item, so a crash surfaces to the A2A caller as `Failed` — never the
    /// silent `Done{"unknown"}` that downstream reads as a clean `Completed`.
    Failed(BridgeError),
}

enum PromptDriverFailure {
    Sdk(AcpError),
    KillSwitch,
    Watchdog(Option<String>),
    /// The silence cutoff fired. `cause` is an SDK error the agent returned within the cancel
    /// grace, if any.
    SilenceCutoff {
        silence_ms: u64,
        cause: Option<String>,
    },
    /// The turn work cutoff fired, whatever was open.
    WorkCutoff {
        work_cutoff_ms: u64,
        cause: Option<String>,
    },
    DroppedStreamTimeout,
    /// The agent finished the turn, but the records of its stream start, which a liveness bound,
    /// the kill switch or the consumer leaving had stopped the driver waiting for, were still
    /// pending `PENDING_START_RECORDS_WAIT` later, so its completion cannot be recorded after
    /// them.
    StartRecordsPending,
}

/// What ended a prompt driver's wait for the start of its stream to be recorded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptDriverInterrupt {
    Liveness(TurnLivenessCauseV1),
    KillSwitch,
    ConsumerClosed,
}

enum CancelSettle<T, E> {
    Prompt(Result<T, E>),
    KillSwitch,
    GraceElapsed,
}

async fn settle_prompt_after_cancel<F, T, E>(
    prompt_fut: std::pin::Pin<&mut F>,
    kill: &tokio::sync::Notify,
    grace: std::time::Duration,
) -> CancelSettle<T, E>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    tokio::select! {
        // If an SDK terminal and a local deadline are both ready in the same
        // poll, preserve the SDK result and its deeper cause deterministically.
        biased;
        outcome = prompt_fut => CancelSettle::Prompt(outcome),
        _ = kill.notified() => CancelSettle::KillSwitch,
        _ = tokio::time::sleep(grace) => CancelSettle::GraceElapsed,
    }
}

/// The `PromptStart` `Completed` and `PromptStream` `Started` records of a turn, owned so that
/// they can outlive the turn's driver.
type PendingStartRecords =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BridgeError>> + Send>>;

/// Takes over the records of a turn's stream start that were still pending when the turn
/// reported its failure without them, and records the turn's terminal transition, if it has
/// one, only after they succeed. The observer therefore accepts the turn's transitions in the
/// order the driver records them when it can wait, or a prefix of it, never out of order. The
/// flight is bounded by `DETACHED_START_RECORDS_BOUND`, after which it is dropped (cancelling
/// the observer's pending `record`). Each outcome is a typed trace event.
fn spawn_detached_start_records(
    records: PendingStartRecords,
    observer: Arc<dyn DiagnosticObserver>,
    terminal: Option<bridge_core::diagnostics::DiagnosticEvent>,
) {
    tokio::spawn(async move {
        let flight = async {
            records.await?;
            match terminal {
                Some(terminal) => observer.record(terminal).await,
                None => Ok(()),
            }
        };
        match tokio::time::timeout(DETACHED_START_RECORDS_BOUND, flight).await {
            Ok(Ok(())) => AcpTraceEvent::DetachedStartRecordsRecorded,
            Ok(Err(_)) => AcpTraceEvent::DetachedStartRecordsRefused,
            Err(_) => AcpTraceEvent::DetachedStartRecordsAbandoned,
        }
        .emit();
    });
}

// ── SDK connection handle ────────────────────────────────────────────────────
//
// The connection's event loop (`connect_with`) owns a single task that runs
// until the connection closes, so we cannot keep the loop "in line". Instead
// `connect`/`spawn` start the loop in a dedicated tokio task whose `main_fn`
// publishes a clone of the `ConnectionTo<Agent>` handle out through a oneshot,
// then parks until shutdown. All agent-bound requests go through that cloned
// `cx`. (Driving the loop via a command channel is the alternative; a shared
// `cx` is simpler and is what Tasks 2–6 build prompt/cancel on top of.)
struct AcpConn {
    cx: ConnectionTo<Agent>,
    /// Negotiated agent capabilities from `initialize`.
    agent_capabilities: AgentCapabilities,
    /// Authentication methods the agent advertised (drives `authenticate`).
    auth_methods: Vec<AuthMethod>,
    /// Held for the backend's lifetime: the event-loop task parks on the paired
    /// receiver, so dropping this (on backend drop) closes the connection and
    /// lets the loop task exit cleanly. Tasks 2+ may signal it explicitly to
    /// drive shutdown / terminate.
    _shutdown: oneshot::Sender<()>,
    /// Per-turn chunk routing: agent session id → the `Sender` for the turn
    /// currently streaming on that session. Shared with the notification handler
    /// closure registered in `connect`. `prompt` registers a `Sender` here
    /// BEFORE sending `session/prompt` and removes it once the turn ends.
    updates: UpdateRegistry,
    terminal_tombstones: EvidenceTombstones,
    /// The prompt turns live on this connection.
    live_turns: LiveTurns,
}

// ── Per-bridge-session agent state ───────────────────────────────────────────
//
// The bridge multiplexes many bridge sessions (keyed by `bridge_core` `SessionId`)
// over one ACP connection. Each bridge session maps to exactly one agent-minted
// `session/new` session, created LAZILY on first use and reused thereafter.
//
// `AgentSession` is the per-bridge-session state Tasks 2–4 build on:
//   * `agent_id`  — a `OnceCell` so concurrent first-prompts mint the agent
//                   session EXACTLY ONCE; the init future runs once and every
//                   concurrent caller awaits the same result (no double-mint).
//   * `turn_lock` — serializes prompt turns for this session [Cx-M2]: a second
//                   prompt waits here until the in-flight turn releases, so turns
//                   never interleave on one agent session.
//   * `cancel_requested` — the cancel LATCH [Cx-M2]: a `cancel` that races ahead
//                   of `session/new` sets this; the minting task observes it the
//                   instant the id exists and fires `session/cancel` so the
//                   cancel is never dropped.
struct AgentSession {
    /// The agent-minted session id, set exactly once by the `session/new` that
    /// `ensure_session` drives. `OnceCell` guarantees single init under races.
    agent_id: OnceCell<AgentSessionId>,
    /// What else `session/new` returned for this bridge session, and whether
    /// release has unpublished it (see [`MintLedger`]).
    minted: StdMutex<MintLedger>,
    /// Single-flight owner for initialization. The owner moves into a spawned
    /// task, so cancelling the caller that first requested a session cannot
    /// cancel an already-started `session/new`/configuration lifecycle and
    /// leave a durable `Started` without a terminal event.
    init_lock: Arc<Mutex<()>>,
    /// The cwd string that was ACTUALLY passed to `session/new` when this session
    /// was minted. Set by the same shielded single-flight task as `agent_id`
    /// (so it is always set iff the session exists) and used by the immutability
    /// guard: if a later `configure_session` stashes a DIFFERENT cwd for an
    /// already-minted session, `ensure_session` returns `InvalidStateTransition`
    /// rather than silently re-using the old cwd. ACP §11A: a session's cwd is
    /// fixed at `session/new` time.
    minted_cwd: OnceCell<String>,
    /// Cwd selected by the one active mint attempt. `init_lock` makes this
    /// single-valued; the initializer clears it on every exit, while successful
    /// minting transfers durable ownership to `minted_cwd`.
    active_mint_cwd: StdMutex<Option<String>>,
    /// Per-session turn lock. Held for the duration of a prompt turn so turns on
    /// one agent session run strictly sequentially. `Arc<Mutex<()>>` (not a bare
    /// field) so `prompt` can take an OWNED guard (`lock_owned`) and move it into
    /// the driver task that holds it for the whole streamed turn.
    turn_lock: Arc<Mutex<()>>,
    /// Serializes the `session/fork` requests that fork THIS session, so concurrent forks of one
    /// settled source queue behind each other instead of seeing each other's hold on `turn_lock` as
    /// an in-flight turn. Not held by turns: it never delays the source or any fork's own turns.
    fork_serial: Arc<Mutex<()>>,
    /// Operation-scoped accepted-work evidence for the turn that owns
    /// `turn_lock`. Routing ends as soon as the SDK result is terminal, but
    /// completion observation can still be in flight; this slot deliberately
    /// outlives the routing entry and is cleared before the turn lock releases.
    turn_accepted: Arc<StdMutex<Option<Arc<AtomicBool>>>>,
    /// The advertised config surface from `session/new`, refreshed by later
    /// `session/set_config_option` calls so warm config reconcile can reuse it.
    config_surface: StdMutex<Option<ConfigSurface>>,
    /// Cancel latch: set by `request_cancel` when a cancel arrives before the
    /// agent session exists, so the minting task can fire `session/cancel` as
    /// soon as the id is known.
    cancel_requested: AtomicBool,
    /// Per-turn KILL SWITCH the grace escalation fires to unblock a hung driver.
    /// `prompt` installs a FRESH `Notify` here for each turn and hands the driver
    /// a clone; the driver `select!`s on it so that, when a cancelled turn does
    /// not complete within grace, the cancel watcher (or the driver's own
    /// drop-path) can notify it to abandon its `send_request` await — surfacing a
    /// terminal `Err`, releasing the lock, and ending the caller's stream even if
    /// the agent never answers. `None` between turns. (Alongside this we also
    /// `terminate()` a real `OwnedProcessTreeV1` child so a runaway agent PROCESS is
    /// actually killed; the kill switch is what makes the in-process transport —
    /// which has no process to kill — unblock deterministically too.)
    turn_kill: Arc<StdMutex<Option<Arc<tokio::sync::Notify>>>>,
}

/// Which agent sessions one bridge session minted beyond its published
/// `agent_id`, and who closes them. A single lock orders a mint publishing or
/// abandoning its id against release collecting the entry's ids, so each
/// minted id has exactly one closer. The same lock orders a turn starting
/// against release beginning (see [`AgentSession::admit_turn`]).
#[derive(Default)]
struct MintLedger {
    /// Set by the release that unpublishes the entry, under the same hold of
    /// the session map as the removal and before that release's cancel goes
    /// out. A released entry never gains an `agent_id`, starts no further
    /// mint, and admits no further turn: whatever `session/new` returns for
    /// it is only closed.
    released: bool,
    /// Ids a `session/new` returned that never became `agent_id` and that
    /// nobody has collected yet: a mint whose mode/model/effort setup fails
    /// abandons its agent-side session, and the retry mints another.
    abandoned: Vec<AgentSessionId>,
    /// Left by release's close flight once it has collected the ids above.
    /// An id abandoned after that, by a mint the flight did not or could not
    /// wait for, is closed through this instead of being collected.
    late_closer: Option<SessionCloser>,
}

impl AgentSession {
    fn new() -> Self {
        Self {
            agent_id: OnceCell::new(),
            minted: StdMutex::new(MintLedger::default()),
            init_lock: Arc::new(Mutex::new(())),
            minted_cwd: OnceCell::new(),
            active_mint_cwd: StdMutex::new(None),
            turn_lock: Arc::new(Mutex::new(())),
            fork_serial: Arc::new(Mutex::new(())),
            turn_accepted: Arc::new(StdMutex::new(None)),
            config_surface: StdMutex::new(None),
            cancel_requested: AtomicBool::new(false),
            turn_kill: Arc::new(StdMutex::new(None)),
        }
    }

    fn minted(&self) -> std::sync::MutexGuard<'_, MintLedger> {
        self.minted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record that release is taking this entry out of the session map.
    fn mark_released(&self) {
        self.minted().released = true;
    }

    /// Whether release has unpublished this entry. A caller still holding it
    /// must neither mint for it nor reuse what was minted for it.
    fn is_released(&self) -> bool {
        self.minted().released
    }

    /// Run `start`, which puts a turn on the wire for this entry's agent
    /// session, unless release has unpublished the entry. The ledger lock is
    /// held throughout, so `start` and [`Self::mark_released`] cannot
    /// interleave: a turn is either on the wire before the release that
    /// cancels it begins, or it never starts.
    fn admit_turn<T>(&self, start: impl FnOnce() -> T) -> Option<T> {
        let minted = self.minted();
        (!minted.released).then(start)
    }

    /// Publish the id a mint settled on, with the cwd it was minted for.
    /// Refused once release has unpublished the entry: the id then stays with
    /// the mint's [`AbandonedMintGuard`] and is closed, never used.
    fn publish_minted(&self, agent_id: AgentSessionId, cwd: String) -> Result<(), BridgeError> {
        // Held to the end, so publication and release cannot interleave.
        let minted = self.minted();
        if minted.released {
            return Err(BridgeError::InvalidStateTransition);
        }
        // The cwd goes first, so whoever can see the id can see its cwd. `set`
        // on a `OnceCell` can only fail if already set (impossible here since
        // the mint owns the single-flight init guard); ignore the result.
        let _ = self.minted_cwd.set(cwd);
        self.agent_id
            .set(agent_id)
            .map_err(|_| BridgeError::InvalidStateTransition)
    }

    /// Take in an id that a mint received from `session/new` and did not
    /// publish. Release's close flight collects it, unless that flight has
    /// been and gone, in which case the id is closed from here.
    fn abandon_minted(&self, agent_id: AgentSessionId) {
        let mut minted = self.minted();
        match minted.late_closer.clone() {
            Some(closer) => {
                drop(minted);
                closer.close_late(agent_id);
            }
            None => minted.abandoned.push(agent_id),
        }
    }

    /// The ids abandoned so far. They are settled and never carried a turn,
    /// so release's close flight has nothing to wait for before closing them.
    fn take_abandoned(&self) -> Vec<AgentSessionId> {
        std::mem::take(&mut self.minted().abandoned)
    }

    /// Give release's close flight what is left for it to close: the ids
    /// abandoned since [`Self::take_abandoned`], and the published one. They
    /// come apart because only the published id can have carried a turn.
    /// `closer` stays behind for whatever a mint abandons after this.
    fn hand_over_minted(
        &self,
        closer: &SessionCloser,
    ) -> (Vec<AgentSessionId>, Option<AgentSessionId>) {
        let mut minted = self.minted();
        minted.late_closer = Some(closer.clone());
        (
            std::mem::take(&mut minted.abandoned),
            self.agent_id.get().cloned(),
        )
    }
}

/// What a mint needs to create its agent session by `session/fork` instead of `session/new`: the
/// agent session being forked, and that session's turn lock, held until the adapter has answered so
/// no turn can start on the source while its history is being copied. `serial` keeps a sibling fork
/// of the same source from running its own `session/fork` meanwhile (see
/// [`AgentSession::fork_serial`]). `deadline` ends the fork's setup, counted from when
/// `serial` was acquired: the `session/fork` answer and the mode, model and effort configuration
/// that follows must all fit in it.
struct ForkMint {
    deadline: tokio::time::Instant,
    source_id: AgentSessionId,
    source_turn: OwnedMutexGuard<()>,
    serial: OwnedMutexGuard<()>,
}

struct ActiveMintCwdGuard(Arc<AgentSession>);

impl Drop for ActiveMintCwdGuard {
    fn drop(&mut self) {
        if let Ok(mut active_cwd) = self.0.active_mint_cwd.lock() {
            *active_cwd = None;
        }
    }
}

/// Hands the id one mint attempt received from `session/new` back to its
/// entry as abandoned unless that attempt goes on to publish it, on every
/// exit including abort.
struct AbandonedMintGuard {
    entry: Arc<AgentSession>,
    agent_id: Option<AgentSessionId>,
}

impl AbandonedMintGuard {
    fn arm(entry: Arc<AgentSession>, agent_id: AgentSessionId) -> Self {
        Self {
            entry,
            agent_id: Some(agent_id),
        }
    }

    fn published(&mut self) {
        self.agent_id = None;
    }
}

impl Drop for AbandonedMintGuard {
    fn drop(&mut self) {
        if let Some(agent_id) = self.agent_id.take() {
            self.entry.abandon_minted(agent_id);
        }
    }
}

/// One `session/close` on the wire with the instant its answer is awaited
/// until, or the typed reason it never got there.
type PendingClose =
    Result<(SentRequest<CloseSessionResponse>, tokio::time::Instant), AcpTraceEvent>;

/// How many closes a [`SessionCloser`] sends, or settles, before it yields to
/// the runtime. An entry's backlog of abandoned ids has no bound of its own,
/// and the release caller's deadline can only fire between polls of the
/// flight.
const CLOSE_BATCH: usize = 32;

/// What sending `session/close` needs from the backend, cloned out of it so
/// that a close can outlive the release call that asked for it.
///
/// Close ownership: from the moment release takes an entry out of the session
/// map, every agent session id that `session/new` returned for it is owed one
/// `session/close`. Two things end that: the close going on the wire, or the
/// connection being fenced, when the adapter is being torn down and takes the
/// session with it. Elapsed time never does.
#[derive(Clone)]
struct SessionCloser {
    cx: ConnectionTo<Agent>,
    dispatch_gate: Arc<StdMutex<()>>,
    unavailable: Arc<AtomicBool>,
    /// [`AcpConfig::cancel_grace`]: how long the answer to a close is awaited,
    /// counted from when that close was sent.
    grace: Duration,
    owner_key_fingerprint: i64,
    /// Pause taken before each request, to walk dispatch past the release
    /// caller's deadline.
    #[cfg(test)]
    dispatch_delay: Option<Duration>,
    /// How many closes this closer and its clones have put on the wire, for
    /// a test to sample while a flight is still dispatching.
    #[cfg(test)]
    sent: Arc<std::sync::atomic::AtomicUsize>,
}

impl SessionCloser {
    /// The outcome a flight records for a mint that outlived its deadline. It
    /// stands for an id that is not known yet, which makes it the only
    /// outcome that can be unsent on a usable connection.
    fn mint_outlived_deadline(&self) -> AcpTraceEvent {
        AcpTraceEvent::SessionCloseAbandoned {
            owner_key_fingerprint: self.owner_key_fingerprint,
            sent: false,
            connection_unavailable: self.unavailable.load(Ordering::SeqCst),
        }
    }

    /// Release's close flight over an entry it has just unpublished.
    ///
    /// `deadline` is the release caller's. Of the flight's own waits it
    /// bounds one, the wait for a mint still in flight: a mint that outlives
    /// it cannot publish what it mints and closes it itself when it settles.
    /// The wait for the turn lock has no bound. Whoever holds that lock is
    /// still acting on the published session and nothing else would ever
    /// close it, so its close stays pending until the lock is free or the
    /// connection is fenced. The flight takes the lock only to send that
    /// close and lets it go before it waits on any answer. The answer to
    /// each close is awaited for one grace from when that close was sent.
    ///
    /// `dispatched` fires once every close the flight owns is on the wire or
    /// has been refused by the fence. Traces one typed outcome per agent
    /// session and returns them, counting a mint that outlived `deadline` as
    /// one.
    async fn close_released(
        self,
        entry: Arc<AgentSession>,
        deadline: tokio::time::Instant,
        dispatched: oneshot::Sender<()>,
    ) -> Vec<AcpTraceEvent> {
        // A fenced connection takes no close, so there is nothing to wait for.
        let fenced = || self.unavailable.load(Ordering::SeqCst);
        let mut seen = HashSet::new();
        // What earlier mints abandoned is settled and never carried a turn,
        // so it goes out at once instead of behind the two waits below.
        let mut turnless = self.dispatch(entry.take_abandoned(), &mut seen).await;
        // A mint holds `init_lock` until it has published its id or abandoned
        // it, so the lock is how the flight learns of an id that `session/new`
        // had yet to settle when release ran. Taking it once is enough: a
        // released entry starts no further mint.
        let mint_settled = fenced()
            || tokio::time::timeout_at(deadline, entry.init_lock.lock())
                .await
                .is_ok();
        let (abandoned, published) = entry.hand_over_minted(&self);
        if !mint_settled && abandoned.is_empty() && published.is_none() {
            // The mint outlived the deadline, so there is no id to close yet.
            // It cannot publish what it mints and closes it itself when it
            // settles (`abandon_minted`).
            turnless.push(Err(self.mint_outlived_deadline()));
        }
        // What that mint abandoned in the meantime never carried a turn
        // either, so it does not wait for the turn lock.
        turnless.extend(self.dispatch(abandoned, &mut seen).await);
        let after_turn = async {
            let mut pending = Vec::new();
            if let Some(agent_id) = published {
                // Whoever holds the turn lock is still acting on the
                // published session: a turn the preceding cancel is
                // unwinding, a finished turn persisting its outcome, a prompt
                // yet to be refused admission, a config reconcile. Closing
                // underneath any of them could turn a clean cancel into an
                // agent error, so the close goes out only once the lock is
                // free, however long that takes: giving up would leave the
                // session open with nobody left to close it.
                let turn = if fenced() {
                    None
                } else {
                    Some(entry.turn_lock.lock().await)
                };
                pending = self.dispatch(vec![agent_id], &mut seen).await;
                // The lock orders the send alone. It is free again before
                // the flight signals dispatch or waits on the answer, so a
                // prompt queued behind it is refused now, not a grace later.
                drop(turn);
            }
            // Nobody may still be listening; the flight finishes regardless.
            let _ = dispatched.send(());
            self.settle(pending).await
        };
        // The closes already sent are answered while the published id waits
        // for the turn lock, so their outcomes are not held behind that wait.
        let (mut outcomes, after_turn) = tokio::join!(self.settle(turnless), after_turn);
        outcomes.extend(after_turn);
        outcomes
    }

    /// Run [`Self::close_released`] as a task of its own and wait for it to
    /// have dispatched, though never past `deadline`: the cancel grace bounds
    /// the release caller, not the flight. The flight is spawned before the
    /// first wait, so a release caller that stops waiting, or is itself
    /// cancelled, cannot strand a close, and one that waits is held neither
    /// by a turn lock that stays taken, nor by the agent's answers, nor by a
    /// backlog of abandoned ids the flight is still working through. Returns
    /// the flight, which runs on whether or not it is joined.
    async fn fly_released(
        self,
        entry: Arc<AgentSession>,
        deadline: tokio::time::Instant,
    ) -> tokio::task::JoinHandle<Vec<AcpTraceEvent>> {
        let (dispatched, dispatch_settled) = oneshot::channel();
        let flight = tokio::spawn(self.close_released(entry, deadline, dispatched));
        // An error from the signal only means the flight is gone.
        let _ = tokio::time::timeout_at(deadline, dispatch_settled).await;
        flight
    }

    /// Close one id that a mint abandoned after its release's flight had
    /// collected the entry, as a task of its own. The id never carried a
    /// turn, so it goes out at once unless the connection is fenced.
    fn close_late(self, agent_id: AgentSessionId) {
        // Without a runtime the backend is going down, adapter and all.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let pending = self.dispatch(vec![agent_id], &mut HashSet::new()).await;
            self.settle(pending).await;
        });
    }

    /// Put `session/close` on the wire for each id not yet `seen`, in order.
    /// Every request is checked against the fence on its own, so once the
    /// fence closes the rest come back unsent. Nothing else holds one back.
    ///
    /// The runtime gets a turn after every [`CLOSE_BATCH`] ids, so no backlog
    /// is worked through in one poll and the release caller's deadline fires
    /// on time on a single-threaded runtime too. Every id is still
    /// dispatched: yielding delays the rest, it never drops them.
    async fn dispatch(
        &self,
        agent_ids: Vec<AgentSessionId>,
        seen: &mut HashSet<AgentSessionId>,
    ) -> Vec<PendingClose> {
        let mut pending = Vec::with_capacity(agent_ids.len());
        for (position, agent_id) in agent_ids.into_iter().enumerate() {
            if position > 0 && position.is_multiple_of(CLOSE_BATCH) {
                tokio::task::yield_now().await;
            }
            if !seen.insert(agent_id.clone()) {
                continue;
            }
            #[cfg(test)]
            if let Some(delay) = self.dispatch_delay {
                tokio::time::sleep(delay).await;
            }
            pending.push(self.send(agent_id));
        }
        pending
    }

    /// Send one `session/close`, unless the connection is fenced. The fence
    /// is the only refusal: no deadline leaves a known id unsent.
    fn send(&self, agent_id: AgentSessionId) -> PendingClose {
        // Same short, non-awaiting gate as prompt installation: once
        // escalation or retirement closes the fence, nothing more is sent.
        let _dispatch = self
            .dispatch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(AcpTraceEvent::SessionCloseAbandoned {
                owner_key_fingerprint: self.owner_key_fingerprint,
                sent: false,
                connection_unavailable: true,
            });
        }
        let sent = self.cx.send_request(CloseSessionRequest::new(agent_id));
        #[cfg(test)]
        self.sent.fetch_add(1, Ordering::SeqCst);
        Ok((sent, tokio::time::Instant::now() + self.grace))
    }

    /// Wait for the answer to each close that was sent, until that close's
    /// own deadline, then type and trace every outcome. An answer that is
    /// already in, or a close that was never sent, takes no wait at all, so
    /// the runtime gets a turn after every [`CLOSE_BATCH`] outcomes here as
    /// it does in [`Self::dispatch`].
    async fn settle(&self, pending: Vec<PendingClose>) -> Vec<AcpTraceEvent> {
        let owner_key_fingerprint = self.owner_key_fingerprint;
        let mut outcomes = Vec::with_capacity(pending.len());
        for (position, close) in pending.into_iter().enumerate() {
            if position > 0 && position.is_multiple_of(CLOSE_BATCH) {
                tokio::task::yield_now().await;
            }
            let outcome = match close {
                Ok((sent, answer_by)) => {
                    match tokio::time::timeout_at(answer_by, sent.block_task()).await {
                        Ok(Ok(_)) => AcpTraceEvent::SessionCloseAcknowledged {
                            owner_key_fingerprint,
                        },
                        // Retirement or escalation fails or starves a request
                        // already on the wire. That is this bridge's own
                        // teardown, not the agent's verdict on the close.
                        _ if self.unavailable.load(Ordering::SeqCst) => {
                            AcpTraceEvent::SessionCloseAbandoned {
                                owner_key_fingerprint,
                                sent: true,
                                connection_unavailable: true,
                            }
                        }
                        Ok(Err(error)) => AcpTraceEvent::SessionCloseRejected {
                            owner_key_fingerprint,
                            rpc_code: AcpBackend::error_code_i64(error.code),
                        },
                        Err(_) => AcpTraceEvent::SessionCloseUnanswered {
                            owner_key_fingerprint,
                        },
                    }
                }
                Err(unsent) => unsent,
            };
            outcome.emit();
            outcomes.push(outcome);
        }
        outcomes
    }
}

struct MintProcessEvidenceGuard {
    stderr_ring: Option<ProcessStderrRing>,
    credential_delivery_uncertain: bool,
}

impl MintProcessEvidenceGuard {
    fn new(stderr_ring: Option<ProcessStderrRing>) -> Self {
        Self {
            stderr_ring,
            credential_delivery_uncertain: false,
        }
    }

    fn arm(&mut self) {
        self.credential_delivery_uncertain = true;
    }

    fn commit(&mut self) {
        self.credential_delivery_uncertain = false;
    }
}

impl Drop for MintProcessEvidenceGuard {
    fn drop(&mut self) {
        if self.credential_delivery_uncertain {
            if let Some(stderr_ring) = self.stderr_ring.as_ref() {
                stderr_ring.retain_metadata_only();
            }
        }
    }
}

struct TurnAcceptanceGuard {
    slot: Arc<StdMutex<Option<Arc<AtomicBool>>>>,
    accepted: Arc<AtomicBool>,
}

impl TurnAcceptanceGuard {
    fn install(slot: Arc<StdMutex<Option<Arc<AtomicBool>>>>, accepted: Arc<AtomicBool>) -> Self {
        *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&accepted));
        Self { slot, accepted }
    }
}

impl Drop for TurnAcceptanceGuard {
    fn drop(&mut self) {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|accepted| Arc::ptr_eq(accepted, &self.accepted))
        {
            *slot = None;
        }
    }
}

#[derive(Clone, Default)]
struct ConfigSurface {
    opts: Vec<SessionConfigOption>,
    models: Option<SessionModelState>,
    /// True when `session/set_config_option` returned an empty refreshed list after
    /// `ModelDecision::Apply`, so `opts` fell back to the pre-change `opts0` and
    /// `current_model` cannot be attributed truthfully to the applied model.
    model_unconfirmed: bool,
}

impl ConfigSurface {
    fn new(opts: Vec<SessionConfigOption>, models: Option<SessionModelState>) -> Self {
        Self {
            opts,
            models,
            model_unconfirmed: false,
        }
    }

    fn with_model_unconfirmed(mut self, model_unconfirmed: bool) -> Self {
        self.model_unconfirmed = model_unconfirmed;
        self
    }

    fn supports_effort_model_ids(&self) -> bool {
        self.models
            .as_ref()
            .is_some_and(SessionModelState::supports_effort_suffix)
    }
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum ApplyPurpose {
    Mint,
    Warm,
}

enum ApplyConfigError {
    NotAdvertised(BridgeError),
    Rejected(BridgeError),
}

#[derive(Debug)]
struct TeardownFailure {
    error: BridgeError,
    prompt_may_have_been_accepted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelDispatch {
    Delivered,
    Latched,
}

#[derive(Clone)]
struct SessionConfigSnapshot {
    desired_cwd: String,
    config: EffectiveConfig,
    /// `None` is the V1 static-config fallback. `Some`, including an empty vector, is an exact
    /// already-rendered V2 delivery and must never consult `AcpConfig.mcp`.
    bound_mcp: Option<Vec<McpServerSpec>>,
}

#[derive(Clone)]
struct SessionConfigStash {
    spec: SessionSpec,
    bound_mcp: Option<Vec<McpServerSpec>>,
}

// ── Public struct ────────────────────────────────────────────────────────────

pub struct AcpBackend {
    /// SDK connection handle. Always present (all constructors build the SDK
    /// connection); `Option` only so the `cx()`/`updates()` accessors have a
    /// clean error seam if a future constructor ever leaves it unset.
    conn: Option<AcpConn>,
    /// Trusted executable provenance; never inferred from a model name.
    opencode_adapter: bool,
    /// The spawned `OwnedProcessTreeV1` capability, held for the backend lifetime so
    /// ordinary drop reaches the process flight instead of a raw child backstop.
    /// `Some` on the `spawn`/`from_child` paths (we own the child); `None` on
    /// `connect` (in-process transport).
    ///
    /// Behind an `Arc<StdMutex<Option<_>>>` so cancel, driver escalation,
    /// registry retirement, and backend drop all clone the same live capability.
    /// The retained flight elects one signal driver; every other adapter path joins
    /// the shared result instead of treating a taken `None` as successful teardown.
    supervised: Arc<StdMutex<Option<OwnedProcessTreeV1>>>,
    /// Process-scoped stderr evidence retained independently from the child
    /// owner so prompt attempts can snapshot a cursor without retaining the
    /// operation observer on the cached backend.
    stderr_ring: Option<ProcessStderrRing>,
    /// Static config (cwd for `session/new`, model/mode for later tasks).
    config: Option<AcpConfig>,
    /// One private, joinable container-removal flight. Public `AcpConfig`
    /// retains its legacy literal shape; production may inject a typed
    /// controller while legacy callers are adapted from `ContainerReap`.
    container_reap: Option<ReapController>,
    /// Idempotency flag for the `:ro` container reaper (shared across the teardown sites: cancel-escalate,
    /// retire, Drop). Always present; reaping is a no-op when `config.container` is `None`.
    reaped: Arc<AtomicBool>,
    /// Set when bounded cancellation escalates the shared connection. The real
    /// process is terminated; the flag also fences the in-process transport so
    /// no later prompt can overlap work from an agent that ignored cancel.
    unavailable: Arc<AtomicBool>,
    /// Orders the final availability check plus SDK request installation
    /// against connection-wide escalation and retirement. No await occurs
    /// while held.
    dispatch_gate: Arc<StdMutex<()>>,
    /// bridge-session-key → per-session agent state. The map itself is behind a
    /// `Mutex` held ONLY long enough to look up / insert the `Arc<AgentSession>`;
    /// it is dropped before any `session/new` await so the mint of one session
    /// never blocks lookups of another.
    sessions: Arc<Mutex<HashMap<SessionId, Arc<AgentSession>>>>,
    /// Bounded catalog snapshots captured from the exact live session/new surface after requested
    /// model/effort/mode configuration settles. Kept separately so the synchronous backend port
    /// never turns async session-map contention into a false "catalog unavailable" result.
    session_catalogs: Arc<StdMutex<HashMap<SessionId, AgentCaps>>>,
    /// Monotonic process-wide set of resolved MCP credential values delivered to this shared
    /// adapter process across all sessions (both configured and bound MCP specs, expanded with
    /// each session's cwd). Ensures one session's delivered credential can never leak through
    /// another session's `session_catalog` / `resolved_raw_model` (Issue #211).
    delivered_redaction_values: Arc<StdMutex<HashSet<String>>>,
    /// Per-bridge-session spec stash (Increment 3b/session-cwd). Dispatch (T10)
    /// calls [`Self::configure_session`] to insert the `SessionSpec` (effective
    /// `model`/`effort`/`mode` + `cwd`) for a session BEFORE its first prompt;
    /// [`Self::ensure_session_for`] reads THIS map (keyed by the bridge `SessionId`) at
    /// lazy mint and applies the values, so a live registry config edit affects new
    /// sessions with no respawn and per-request overrides stay isolated per session.
    /// Behind a plain `std::sync::Mutex` (only short, non-async insert/lookup/remove
    /// under it).
    ///
    /// FALLBACK: a session with NO stash entry (direct callers / the gated e2es that
    /// don't go through `configure_session`) falls back to [`AcpConfig`]'s static
    /// `model`/`mode`, preserving the pre-3b behavior.
    session_cfg: Arc<StdMutex<HashMap<SessionId, SessionConfigStash>>>,
    /// Per-turn metadata stashed by the A2A producer immediately before the next
    /// prompt. `prompt_inner` takes it at entry, before lazy session minting, so
    /// early setup errors cannot leave stale metadata for a later turn.
    pending_turn_meta: StdMutex<HashMap<SessionId, TurnMeta>>,
    /// The liveness request a caller with no `TurnMeta` staged for the next prompt
    /// (`configure_turn_liveness`). Taken at the same point as `pending_turn_meta`.
    pending_turn_liveness: StdMutex<HashMap<SessionId, TurnLivenessRequestV1>>,
    prefix_attestation_capability: PrefixAttestationCapability,
    terminal_evidence_capability: EvidenceCapability,
    /// Policy engine that decides reverse `session/request_permission` requests.
    /// Defaults to an internal auto-approve impl (the deployed 3a policy); a
    /// caller (Task 6's `main`) threads a concrete engine via [`Self::with_policy`].
    ///
    /// Behind `Arc<StdMutex<Arc<dyn PolicyEngine>>>` so the SAME handle is shared
    /// with the permission handler registered inside [`Self::connect`]'s event-loop
    /// task, yet [`Self::with_policy`] — which runs AFTER `connect` returns — can
    /// still SWAP the engine the already-registered handler reads. The handler
    /// clones the inner `Arc` out under the lock (no await held), so swapping never
    /// races a decision.
    policy: PolicyHandle,
    /// Shared registry used by deferred interactive permission requests. This is
    /// a swappable handle for the same reason as `policy`: `connect` registers the
    /// ACP handler before builder-style injection can run.
    permission_registry: PermissionRegistryHandle,
    /// Bounded operator-decision wait for deferred permissions.
    perm_timeout_ms: Arc<AtomicU64>,
    #[cfg(test)]
    prompt_snapshot_hook: StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Fires once `prompt_inner` has resolved its bridge key to an entry and
    /// before it does anything with that entry.
    #[cfg(test)]
    prompt_entry_hook: StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    before_process_redactor_hook: StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    fail_deferred_cancel_send: Arc<AtomicBool>,
    #[cfg(test)]
    fail_cancel_send: Arc<AtomicBool>,
    #[cfg(test)]
    fail_process_owner_attach: Arc<AtomicBool>,
    #[cfg(test)]
    fail_process_owner_detach: Arc<AtomicBool>,
}

/// Shared, swappable handle to the active [`PolicyEngine`]. See [`AcpBackend::policy`].
type PolicyHandle = Arc<StdMutex<Arc<dyn PolicyEngine>>>;
type PermissionRegistryHandle = Arc<StdMutex<Option<Arc<PermissionRegistry>>>>;

/// Hold the containerized spawn phase open until the exact named object has actually crossed its
/// runtime start boundary. Unknown observations preserve the historical ACP handshake diagnosis; only
/// a positively observed pre-start object can become a typed container-runtime failure.
async fn await_container_start(
    controller: Option<&ReapController>,
    supervised: &mut OwnedProcessTreeV1,
    deadline: tokio::time::Instant,
) -> Result<(), ContainerStartFailure> {
    let Some(controller) = controller.filter(|controller| controller.has_start_probe()) else {
        return Ok(());
    };
    let mut saw_not_started = false;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return if saw_not_started {
                Err(ContainerStartFailure::TimedOut)
            } else {
                Ok(())
            };
        }
        let state = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => {
                return if saw_not_started {
                    Err(ContainerStartFailure::TimedOut)
                } else {
                    Ok(())
                };
            }
            state = controller.probe_start_state() => state,
        };
        match state {
            ContainerStartState::NotStarted => {
                saw_not_started = true;
                controller
                    .capture_production_identity()
                    .await
                    .map_err(|_| ContainerStartFailure::IdentityUnavailable)?;
            }
            ContainerStartState::Started => {
                controller
                    .capture_production_identity()
                    .await
                    .map_err(|_| ContainerStartFailure::IdentityUnavailable)?;
                return Ok(());
            }
            ContainerStartState::Unknown => {}
        }

        if supervised.child_mut().try_wait().ok().flatten().is_some() {
            return if saw_not_started {
                Err(ContainerStartFailure::ProcessExited)
            } else {
                Ok(())
            };
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            return if saw_not_started {
                Err(ContainerStartFailure::TimedOut)
            } else {
                Ok(())
            };
        }
        tokio::time::sleep_until(std::cmp::min(deadline, now + CONTAINER_START_POLL_INTERVAL))
            .await;
    }
}

/// Sample the bridge-owned ACP child without waiting. Once the bridge has terminated the process,
/// the termination holds the child, and that reads `Unknown`, not `Exited`: the termination may
/// still be in its grace or may have failed to reap the child, and this probe saw no exit status.
/// The liveness is terminal evidence only and decides no outcome.
fn owned_child_liveness(
    supervised: &StdMutex<Option<OwnedProcessTreeV1>>,
) -> bridge_core::terminal_evidence::AcpChildLiveness {
    use bridge_core::terminal_evidence::AcpChildLiveness;
    let Ok(mut supervised) = supervised.lock() else {
        return AcpChildLiveness::Unknown;
    };
    let Some(mut child) = supervised
        .as_mut()
        .and_then(OwnedProcessTreeV1::try_child_mut)
    else {
        return AcpChildLiveness::Unknown;
    };
    match child.try_wait() {
        Ok(None) => AcpChildLiveness::Live,
        Ok(Some(_)) => AcpChildLiveness::Exited,
        Err(_) => AcpChildLiveness::Unknown,
    }
}

fn process_action_failed<E>(result: &Result<ResourceActionResultV1, E>) -> bool {
    match result {
        Err(_) => true,
        Ok(result) => !matches!(
            result.disposition,
            ResourceActionDispositionV1::Complete | ResourceActionDispositionV1::NotNeeded
        ),
    }
}

fn optional_process_action_failed<E>(result: &Result<Option<ResourceActionResultV1>, E>) -> bool {
    match result {
        Err(_) => true,
        Ok(Some(result)) => !matches!(
            result.disposition,
            ResourceActionDispositionV1::Complete | ResourceActionDispositionV1::NotNeeded
        ),
        Ok(None) => false,
    }
}

fn record_unpublished_blocking_process_action<E>(
    result: &Result<ResourceActionResultV1, E>,
) -> bool {
    let failed = process_action_failed(result);
    if failed {
        AcpTraceEvent::ProcessFlightUnpublishedBlockingRefused.emit();
    }
    failed
}

fn record_unpublished_async_process_action<E>(result: &Result<ResourceActionResultV1, E>) -> bool {
    let failed = process_action_failed(result);
    if failed {
        AcpTraceEvent::ProcessFlightUnpublishedAsyncRefused.emit();
    }
    failed
}

fn record_backend_final_drop_process_action<E>(
    result: &Result<Option<ResourceActionResultV1>, E>,
) -> bool {
    let failed = optional_process_action_failed(result);
    if failed {
        AcpTraceEvent::ProcessFlightBackendDropRefused.emit();
    }
    failed
}

/// One runtime-independent cleanup flight. The thread owns both resources; this handle remains in the
/// initializer across its async wait, so cancellation or runtime shutdown joins the same flight in Drop.
struct UnpublishedContainerCleanup {
    worker: Option<std::thread::JoinHandle<Option<ReapFailure>>>,
    settled: Option<tokio::sync::oneshot::Receiver<Option<ReapFailure>>>,
}

impl UnpublishedContainerCleanup {
    fn start(
        supervised: OwnedProcessTreeV1,
        controller: ReapController,
    ) -> Result<Self, ReapFailure> {
        let (settled_tx, settled) = tokio::sync::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("a2a-unpublished-container-cleanup".to_owned())
            .spawn(move || {
                let termination = supervised.terminate_blocking(TERMINATE_GRACE);
                record_unpublished_blocking_process_action(&termination);
                let result = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(controller.reap_observed()).err(),
                    Err(_) => Some(ReapFailure::Spawn),
                };
                let _ = settled_tx.send(result);
                result
            })
            .map_err(|_| ReapFailure::Spawn)?;
        Ok(Self {
            worker: Some(worker),
            settled: Some(settled),
        })
    }

    async fn wait(mut self) -> Option<ReapFailure> {
        let settled = self
            .settled
            .take()
            .expect("unpublished cleanup receiver must remain owned");
        let _ = settled.await;
        self.join_worker()
    }

    fn join(mut self) -> Option<ReapFailure> {
        self.join_worker()
    }

    fn join_worker(&mut self) -> Option<ReapFailure> {
        let worker = self
            .worker
            .take()
            .expect("unpublished cleanup worker must remain owned");
        match worker.join() {
            Ok(result) => result,
            Err(_) => Some(ReapFailure::WorkerPanicked),
        }
    }
}

impl Drop for UnpublishedContainerCleanup {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.join_worker();
        }
    }
}

/// Own the local runtime client and exact named-container cleanup from the instant process spawn
/// succeeds until a backend receives that process. Dropping any cancellable pre-publication await starts
/// the same ordered cleanup flight; ordinary errors join it and successful publication disarms it.
struct UnpublishedContainerSpawn {
    supervised: Option<OwnedProcessTreeV1>,
    controller: Option<ReapController>,
}

impl UnpublishedContainerSpawn {
    fn new(supervised: OwnedProcessTreeV1, controller: Option<ReapController>) -> Self {
        Self {
            supervised: Some(supervised),
            controller,
        }
    }

    fn supervised_mut(&mut self) -> &mut OwnedProcessTreeV1 {
        self.supervised
            .as_mut()
            .expect("unpublished supervised process must remain owned")
    }

    fn publish(mut self) -> OwnedProcessTreeV1 {
        self.controller = None;
        self.supervised
            .take()
            .expect("published supervised process must remain owned")
    }

    /// The failed connection never publishes a backend owner. Stop and reap its exact
    /// process/container in that order, and do not return while the bounded removal attempt is in flight.
    async fn settle(mut self) -> Option<ReapFailure> {
        let supervised = self
            .supervised
            .take()
            .expect("failed supervised process must remain owned");
        let Some(controller) = self.controller.take() else {
            if supervised.is_legacy_v2() {
                drop(supervised);
            } else {
                let termination = supervised.terminate(TERMINATE_GRACE).await;
                record_unpublished_async_process_action(&termination);
            }
            return None;
        };
        if !controller.has_start_probe() {
            // Public legacy `ReapFn` controllers remain fire-and-forget. Bridge-owned production
            // controllers carry the active probe and therefore use the ordered, joinable container
            // path below. Process cleanup is flight-joined in both cases.
            if supervised.is_legacy_v2() {
                drop(supervised);
            } else {
                let termination = supervised.terminate(TERMINATE_GRACE).await;
                record_unpublished_async_process_action(&termination);
            }
            controller.reap_detached();
            return None;
        }
        match UnpublishedContainerCleanup::start(supervised, controller) {
            Ok(cleanup) => cleanup.wait().await,
            Err(failure) => Some(failure),
        }
    }
}

impl Drop for UnpublishedContainerSpawn {
    fn drop(&mut self) {
        let Some(supervised) = self.supervised.take() else {
            return;
        };
        let Some(controller) = self.controller.take() else {
            if supervised.is_legacy_v2() {
                drop(supervised);
            } else {
                let termination = supervised.terminate_blocking(TERMINATE_GRACE);
                record_unpublished_blocking_process_action(&termination);
            }
            return;
        };
        if !controller.has_start_probe() {
            if supervised.is_legacy_v2() {
                drop(supervised);
            } else {
                let termination = supervised.terminate_blocking(TERMINATE_GRACE);
                record_unpublished_blocking_process_action(&termination);
            }
            controller.reap_detached();
            return;
        }
        // A Drop can run inside Tokio's shutdown context, where spawning on the current handle loses the
        // new task. Settle on a fresh OS thread/runtime and join it before returning from Drop.
        if let Ok(cleanup) = UnpublishedContainerCleanup::start(supervised, controller) {
            let _ = cleanup.join();
        }
    }
}

impl AcpBackend {
    fn install_prompt_request<T>(
        dispatch_gate: &Arc<StdMutex<()>>,
        unavailable: &Arc<AtomicBool>,
        accepted: &Arc<AtomicBool>,
        install: impl FnOnce() -> T,
    ) -> Option<T> {
        let _dispatch = dispatch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if unavailable.load(Ordering::SeqCst) {
            None
        } else {
            let installed = install();
            accepted.store(true, Ordering::SeqCst);
            Some(installed)
        }
    }

    /// Name the agent session a mint has just created, before that mint
    /// publishes it (see [`AcpConfig::rename_new_sessions`]). The id is still
    /// unpublished, so no turn, cancel or prompt can target the session and
    /// no update route exists for it: whatever the adapter emits for the
    /// session during the exchange is dropped by the notification handler,
    /// never delivered to a turn.
    ///
    /// Best effort, sent once and never retried. Uses `session/set_title` when
    /// the adapter advertises `sessionCapabilities.title`, falling back to
    /// `/rename <name>` otherwise. The request goes out under the dispatch
    /// gate, so none is sent on a connection that is already fenced, and its
    /// answer is awaited for at most `bound`. Emits the one typed outcome and
    /// keeps nothing: the caller publishes the session whatever that outcome
    /// is, and an answer that comes after the bound is dropped with the
    /// request.
    async fn rename_minted_session(
        cx: &ConnectionTo<Agent>,
        dispatch_gate: &Arc<StdMutex<()>>,
        unavailable: &Arc<AtomicBool>,
        agent_id: AgentSessionId,
        key: &SessionId,
        plan: MintRenamePlan,
    ) {
        let MintRenamePlan {
            bound,
            fork_cutoff,
            use_set_title,
        } = plan;
        let owner_key_fingerprint = AcpTraceEvent::owner_key_fingerprint(key.as_str());
        let is_fork = fork_cutoff.is_some();
        let outcome = if use_set_title {
            let sent = {
                // Same short, non-awaiting gate as prompt installation: once
                // escalation or retirement closes the fence, no request is sent.
                // On a fork, skip optional naming if the shared gate is contended
                // or the absolute cutoff has already elapsed so publication stays
                // inside `fork_deadline`.
                let _dispatch = if is_fork {
                    match dispatch_gate.try_lock() {
                        Ok(guard) => guard,
                        Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            AcpTraceEvent::SessionRenameSkipped {
                                owner_key_fingerprint,
                            }
                            .emit();
                            return;
                        }
                    }
                } else {
                    dispatch_gate
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                };
                let now = tokio::time::Instant::now();
                let response_cutoff = match fork_cutoff {
                    Some(cutoff) if now < cutoff => Some(cutoff.min(now + bound)),
                    Some(_) => None,
                    None => Some(now + bound),
                };
                if unavailable.load(Ordering::SeqCst) {
                    None
                } else {
                    response_cutoff.map(|cutoff| {
                        (
                            cx.send_request(Self::set_session_title_request(agent_id, key)),
                            cutoff,
                        )
                    })
                }
            };
            match sent {
                None => AcpTraceEvent::SessionRenameSkipped {
                    owner_key_fingerprint,
                },
                Some((sent, cutoff)) => {
                    Self::await_rename_response(
                        sent.block_task(),
                        unavailable,
                        owner_key_fingerprint,
                        cutoff,
                    )
                    .await
                }
            }
        } else {
            let sent = {
                let _dispatch = if is_fork {
                    match dispatch_gate.try_lock() {
                        Ok(guard) => guard,
                        Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            AcpTraceEvent::SessionRenameSkipped {
                                owner_key_fingerprint,
                            }
                            .emit();
                            return;
                        }
                    }
                } else {
                    dispatch_gate
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                };
                // Sample `now` inside the dispatch gate immediately before enqueueing.
                // Never shorten legacy `/rename` below its full `bound` on a fork: an
                // early timeout could let late `/rename` chunks reach the first turn.
                let now = tokio::time::Instant::now();
                let response_cutoff = match fork_cutoff {
                    Some(cutoff) if cutoff.saturating_duration_since(now) >= bound => {
                        Some(now + bound)
                    }
                    Some(_) => None,
                    None => Some(now + bound),
                };
                if unavailable.load(Ordering::SeqCst) {
                    None
                } else {
                    response_cutoff.map(|cutoff| {
                        (
                            cx.send_request(Self::rename_session_request(agent_id, key)),
                            cutoff,
                        )
                    })
                }
            };
            match sent {
                None => AcpTraceEvent::SessionRenameSkipped {
                    owner_key_fingerprint,
                },
                Some((sent, cutoff)) => {
                    Self::await_rename_response(
                        sent.block_task(),
                        unavailable,
                        owner_key_fingerprint,
                        cutoff,
                    )
                    .await
                }
            }
        };
        outcome.emit();
    }

    async fn await_rename_response<T>(
        fut: impl std::future::Future<Output = Result<T, AcpError>>,
        unavailable: &Arc<AtomicBool>,
        owner_key_fingerprint: i64,
        cutoff: tokio::time::Instant,
    ) -> AcpTraceEvent {
        match tokio::time::timeout_at(cutoff, fut).await {
            // Retirement or escalation fails, starves or overtakes a
            // request already on the wire. That is this bridge's own
            // teardown, so whatever the adapter answered after it is not
            // the adapter's verdict on the rename.
            _ if unavailable.load(Ordering::SeqCst) => AcpTraceEvent::SessionRenameInterrupted {
                owner_key_fingerprint,
            },
            Ok(Ok(_)) => AcpTraceEvent::SessionRenameAcknowledged {
                owner_key_fingerprint,
            },
            Ok(Err(error)) => AcpTraceEvent::SessionRenameRejected {
                owner_key_fingerprint,
                rpc_code: Self::error_code_i64(error.code),
            },
            Err(_) => AcpTraceEvent::SessionRenameUnanswered {
                owner_key_fingerprint,
            },
        }
    }

    #[cfg(test)]
    fn turn_prompt_accepted(entry: &AgentSession) -> bool {
        Self::turn_prompt_accepted_handle(entry)
            .is_some_and(|accepted| accepted.load(Ordering::SeqCst))
    }

    fn turn_prompt_accepted_handle(entry: &AgentSession) -> Option<Arc<AtomicBool>> {
        entry
            .turn_accepted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn session_config_snapshot(
        &self,
        key: &SessionId,
    ) -> Result<SessionConfigSnapshot, BridgeError> {
        let Some(config) = self.config.as_ref() else {
            return Err(BridgeError::agent_crashed(
                "no config available for ACP session",
            ));
        };
        let stashed = self
            .session_cfg
            .lock()
            .ok()
            .and_then(|configs| configs.get(key).cloned());
        let desired_cwd = stashed
            .as_ref()
            .and_then(|stash| stash.spec.cwd.as_ref())
            .map(|cwd| cwd.as_str().to_owned())
            .unwrap_or_else(|| config.cwd.to_string_lossy().into_owned());
        let effective_config = stashed.as_ref().map_or_else(
            || EffectiveConfig {
                model: config.model.clone(),
                effort: None,
                mode: config.mode.clone(),
            },
            |stash| stash.spec.config.clone(),
        );
        Ok(SessionConfigSnapshot {
            desired_cwd,
            config: effective_config,
            bound_mcp: stashed.and_then(|stash| stash.bound_mcp),
        })
    }

    fn diagnostic_redactor_for_cwds(&self, cwds: &[String]) -> DiagnosticRedactor {
        let Some(config) = self.config.as_ref() else {
            return DiagnosticRedactor::default();
        };
        let values = cwds
            .iter()
            .flat_map(|cwd| bridge_core::mcp::env_redaction_values(&config.mcp, cwd).into_iter());
        config.diagnostic_redactor.clone().with_known_values(values)
    }

    fn diagnostic_redactor_for_cwds_and_mcp(
        &self,
        cwds: &[String],
        extra_mcp: &[bridge_core::mcp::McpServerSpec],
    ) -> DiagnosticRedactor {
        let base = self.diagnostic_redactor_for_cwds(cwds);
        if extra_mcp.is_empty() {
            return base;
        }
        let values = cwds
            .iter()
            .flat_map(|cwd| bridge_core::mcp::env_redaction_values(extra_mcp, cwd).into_iter());
        base.with_known_values(values)
    }

    fn record_delivered_redaction_values(
        &self,
        cwds: &[String],
        extra_mcp: &[bridge_core::mcp::McpServerSpec],
    ) {
        let mut delivered = self
            .delivered_redaction_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(config) = self.config.as_ref() {
            for cwd in cwds {
                delivered.extend(bridge_core::mcp::env_redaction_values(&config.mcp, cwd));
            }
        }
        if !extra_mcp.is_empty() {
            for cwd in cwds {
                delivered.extend(bridge_core::mcp::env_redaction_values(extra_mcp, cwd));
            }
        }
    }

    fn build_process_catalog_redactor(
        base: Option<&DiagnosticRedactor>,
        delivered: &Arc<StdMutex<HashSet<String>>>,
    ) -> DiagnosticRedactor {
        let values: Vec<String> = delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect();
        base.cloned().unwrap_or_default().with_known_values(values)
    }

    async fn process_catalog_redactor_for_operation(&self, key: &SessionId) -> DiagnosticRedactor {
        let snapshot = self.session_config_snapshot(key).ok();
        let mut cwds = snapshot
            .as_ref()
            .map(|s| vec![s.desired_cwd.clone()])
            .unwrap_or_default();
        let bound_mcp = snapshot.and_then(|s| s.bound_mcp).unwrap_or_default();
        let entry = self.sessions.lock().await.get(key).cloned();
        if let Some(entry) = entry {
            if let Ok(active) = entry.active_mint_cwd.lock() {
                cwds.extend(active.iter().cloned());
            }
            if let Some(minted) = entry.minted_cwd.get() {
                cwds.push(minted.clone());
            }
        }
        self.record_delivered_redaction_values(&cwds, &bound_mcp);
        Self::build_process_catalog_redactor(
            self.config.as_ref().map(|c| &c.diagnostic_redactor),
            &self.delivered_redaction_values,
        )
    }

    fn sanitize_catalog_current_model(catalog: &mut AgentCaps, redactor: &DiagnosticRedactor) {
        if let Some(raw) = catalog.current_model.as_deref() {
            if bridge_core::accounting::sanitize_resolved_raw_model_with_redactor(raw, redactor)
                .is_none()
            {
                catalog.current_model = None;
            }
        }
    }

    async fn diagnostic_redactor_for_operation(&self, key: &SessionId) -> DiagnosticRedactor {
        let snapshot = self.session_config_snapshot(key).ok();
        let mut cwds = snapshot
            .as_ref()
            .map(|s| vec![s.desired_cwd.clone()])
            .unwrap_or_default();
        let bound_mcp = snapshot.and_then(|s| s.bound_mcp).unwrap_or_default();
        let entry = self.sessions.lock().await.get(key).cloned();
        if let Some(entry) = entry {
            if let Ok(active) = entry.active_mint_cwd.lock() {
                cwds.extend(active.iter().cloned());
            }
            if let Some(minted) = entry.minted_cwd.get() {
                cwds.push(minted.clone());
            }
        }
        self.diagnostic_redactor_for_cwds_and_mcp(&cwds, &bound_mcp)
    }

    async fn apply_process_redactor_for_live_sessions(&self, extra_cwd: Option<String>) {
        let Some(stderr_ring) = self.stderr_ring.as_ref() else {
            return;
        };
        // Keep collection and replacement under the map lock. A concurrent mint
        // can publish its active cwd only before or after this critical section,
        // and must run this same method before sending its own session/new. That
        // prevents an older snapshot from overwriting a newer union.
        let sessions = self.sessions.lock().await;
        let mut cwds = Vec::with_capacity(sessions.len().saturating_mul(2).saturating_add(1));
        for entry in sessions.values() {
            if let Ok(active) = entry.active_mint_cwd.lock() {
                cwds.extend(active.iter().cloned());
            }
            if let Some(minted) = entry.minted_cwd.get() {
                cwds.push(minted.clone());
            }
        }
        cwds.extend(extra_cwd);
        stderr_ring.apply_redactor(self.diagnostic_redactor_for_cwds(&cwds));
    }

    fn send_cancel_under_dispatch_fence<E>(
        dispatch_gate: &Arc<StdMutex<()>>,
        unavailable: &Arc<AtomicBool>,
        accepted: impl FnOnce() -> Option<Arc<AtomicBool>>,
        send: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), TeardownFailure>
    where
        E: std::fmt::Display,
    {
        // Route lookup and notification installation share the same short,
        // non-awaiting gate as prompt installation. If cancellation wins while
        // no route is published, a failed send closes the fence before a later
        // prompt can cross the accepted-work barrier. If prompt installation
        // won, its accepted store is visible before the failure sample.
        let _dispatch = dispatch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let accepted = accepted();
        send().map_err(|cause| {
            unavailable.store(true, Ordering::SeqCst);
            TeardownFailure {
                error: BridgeError::agent_crashed(format!(
                    "failed to send session/cancel notification: {cause}"
                )),
                prompt_may_have_been_accepted: accepted
                    .is_some_and(|accepted| accepted.load(Ordering::SeqCst)),
            }
        })
    }

    async fn deferred_cancel_delivery_failure(
        lifecycle: &AcpLifecycle,
        cause: String,
    ) -> BridgeError {
        if let Err(error) = lifecycle
            .record(
                DiagnosticPhase::PromptStart,
                PhaseStatus::Started,
                None,
                Some("acp.prompt_start.deferred_cancel"),
                None,
            )
            .await
        {
            return error;
        }
        lifecycle
            .failure(
                DiagnosticPhase::PromptStart,
                Some(DiagnosticPhase::ConfigApply),
                DiagnosticFailureClass::Transport,
                FailureDisposition::Fatal,
                "acp.prompt_start.deferred_cancel_failed",
                "ACP deferred cancellation could not be delivered before prompt dispatch",
                Some(cause),
                false,
                None,
                None,
                None,
            )
            .await
    }

    async fn require_prompt_connection(&self, lifecycle: &AcpLifecycle) -> Result<(), BridgeError> {
        if !self.unavailable.load(Ordering::SeqCst) {
            return Ok(());
        }
        lifecycle
            .record(
                DiagnosticPhase::PromptStart,
                PhaseStatus::Started,
                None,
                None,
                None,
            )
            .await?;
        Err(lifecycle
            .failure(
                DiagnosticPhase::PromptStart,
                Some(DiagnosticPhase::ConfigApply),
                DiagnosticFailureClass::AgentProcess,
                FailureDisposition::Fatal,
                "acp.prompt_start.connection_terminated",
                "ACP connection was terminated by a prior lifecycle escalation",
                None,
                false,
                None,
                None,
                None,
            )
            .await)
    }

    /// Build the `initialize` request this backend sends to the agent.
    ///
    /// Exposed so the wire-golden test can assert the serialized frame is
    /// conformant (integer `protocolVersion`, no fs/terminal capabilities)
    /// against the SAME value the connection actually transmits.
    #[must_use]
    pub fn initialize_request() -> InitializeRequest {
        // `InitializeRequest::new` defaults `client_capabilities` to
        // `ClientCapabilities::default()`, which advertises no fs read/write and
        // no terminal support — exactly what we want (no fs/terminal seam).
        InitializeRequest::new(ProtocolVersion::V1)
    }

    /// Build the `session/new` request this backend sends to mint an agent
    /// session for a bridge session. `cwd` MUST be an absolute path (ACP §11A);
    /// `mcpServers` is sent as an explicit array (empty when no MCP servers),
    /// never omitted. `mcp` specs have their `{cwd}` args/env substituted with
    /// this session's `cwd` and are converted to `McpServer::Stdio` (ADR-0028).
    ///
    /// Exposed so the wire-golden test can assert the serialized `params` shape
    /// against the SAME value `ensure_session` transmits — not a re-derivation
    /// of the SDK type.
    #[must_use]
    pub fn new_session_request(
        cwd: impl Into<PathBuf>,
        mcp: &[bridge_core::mcp::McpServerSpec],
    ) -> NewSessionRequest {
        let cwd = cwd.into();
        let cwd_str = cwd.to_string_lossy().into_owned();
        let rendered: Vec<McpServerSpec> = mcp
            .iter()
            .map(|spec| spec.substituted_for_managed_agent(&cwd_str))
            .collect();
        Self::new_session_request_from_rendered(cwd, &rendered)
    }

    fn mcp_servers_from_rendered(mcp: &[McpServerSpec]) -> Vec<McpServer> {
        mcp.iter()
            .cloned()
            .map(|server| {
                McpServer::Stdio(
                    McpServerStdio::new(server.name, server.command)
                        .args(server.args)
                        .env(
                            server
                                .env
                                .into_iter()
                                .map(|(name, value)| {
                                    EnvVariable::new(name, value.resolved_value().to_owned())
                                })
                                .collect(),
                        ),
                )
            })
            .collect()
    }

    fn new_session_request_from_rendered(
        cwd: impl Into<PathBuf>,
        mcp: &[McpServerSpec],
    ) -> NewSessionRequest {
        NewSessionRequest::new(cwd).mcp_servers(Self::mcp_servers_from_rendered(mcp))
    }

    /// The `session/fork` request for forking agent session `source` into a session whose cwd and
    /// MCP servers are the ones a first mint of the target would have offered: unbound specs are
    /// rendered for the target cwd exactly as `session/new` renders them (so `{cwd}` is substituted
    /// and the loopback depth marker is delivered); already-bound specs are sent as they are.
    fn fork_session_request(
        source: AgentSessionId,
        cwd: impl Into<PathBuf>,
        mcp: &[McpServerSpec],
        mcp_is_bound: bool,
    ) -> ModelAwareForkSessionRequest {
        let cwd = cwd.into();
        let cwd_str = cwd.to_string_lossy().into_owned();
        let rendered: Vec<McpServerSpec>;
        let mcp = if mcp_is_bound {
            mcp
        } else {
            rendered = mcp
                .iter()
                .map(|spec| spec.substituted_for_managed_agent(&cwd_str))
                .collect();
            &rendered
        };
        ModelAwareForkSessionRequest(
            ForkSessionRequest::new(source, cwd).mcp_servers(Self::mcp_servers_from_rendered(mcp)),
        )
    }

    fn model_aware_new_session_request(
        cwd: impl Into<PathBuf>,
        mcp: &[bridge_core::mcp::McpServerSpec],
    ) -> ModelAwareNewSessionRequest {
        ModelAwareNewSessionRequest::new(Self::new_session_request(cwd, mcp))
    }

    fn model_aware_new_session_request_from_rendered(
        cwd: impl Into<PathBuf>,
        mcp: &[McpServerSpec],
    ) -> ModelAwareNewSessionRequest {
        ModelAwareNewSessionRequest::new(Self::new_session_request_from_rendered(cwd, mcp))
    }

    /// Build the `session/prompt` request the backend sends for a turn: the
    /// agent session id plus each bridge `Part` mapped to a tagged text
    /// `ContentBlock`. ACP §11A: the wire field is `prompt` (an array of tagged
    /// content blocks), NOT `parts`.
    ///
    /// Exposed so the wire-golden test can assert the serialized `params` shape
    /// (`{"sessionId":<id>,"prompt":[{"type":"text","text":<t>}]}`) against the
    /// SAME value `prompt` transmits — not a re-derivation of the SDK type.
    #[must_use]
    pub fn prompt_request(
        agent_id: AgentSessionId,
        parts: &[bridge_core::domain::Part],
    ) -> PromptRequest {
        let blocks: Vec<ContentBlock> = parts
            .iter()
            .map(|p| ContentBlock::Text(TextContent::new(p.text.clone())))
            .collect();
        PromptRequest::new(agent_id, blocks)
    }

    /// The name the bridge gives the agent session it mints for the bridge
    /// session with key `key` (see [`AcpConfig::rename_new_sessions`]): the
    /// key itself, reduced to what is safe as the one argument of a slash
    /// command. Every character outside `[A-Za-z0-9._:@-]` becomes `_`, the
    /// result is cut to [`RENAME_NAME_MAX_CHARS`] characters, and an empty
    /// result becomes [`RENAME_NAME_FALLBACK`].
    fn rename_session_name(key: &str) -> String {
        let name: String = key
            .chars()
            .take(RENAME_NAME_MAX_CHARS)
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '@' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if name.is_empty() {
            RENAME_NAME_FALLBACK.to_owned()
        } else {
            name
        }
    }

    /// Build the ACP v1 `session/set_title` request that names agent session
    /// `agent_id` after the bridge session with key `key`, used when the
    /// adapter advertises `sessionCapabilities.title`.
    pub fn set_session_title_request(
        agent_id: AgentSessionId,
        key: &SessionId,
    ) -> SetSessionTitleRequest {
        SetSessionTitleRequest::new(agent_id, Self::rename_session_name(key.as_str()))
    }

    /// Build the `session/prompt` request that names agent session `agent_id`
    /// after the bridge session with key `key`: the adapter's slash command
    /// `/rename <name>` as the prompt's single text block, used as fallback
    /// when the adapter does not advertise `sessionCapabilities.title`.
    fn rename_session_request(agent_id: AgentSessionId, key: &SessionId) -> PromptRequest {
        let name = Self::rename_session_name(key.as_str());
        PromptRequest::new(
            agent_id,
            vec![ContentBlock::Text(TextContent::new(format!(
                "/rename {name}"
            )))],
        )
    }

    /// Build the `session/cancel` NOTIFICATION this backend sends to cancel an
    /// in-flight turn (via `request_cancel` / the cancel latch). ACP §11A:
    /// `session/cancel` is a NOTIFICATION (no `id`, no response), with
    /// `params:{ "sessionId": <agent id> }`.
    ///
    /// Exposed so the wire-golden test can assert the serialized `params` shape
    /// (`{"sessionId":<id>}`) and notification-shape against the SAME value the
    /// backend transmits — not a re-derivation of the SDK type.
    #[must_use]
    pub fn cancel_notification(agent_id: AgentSessionId) -> CancelNotification {
        CancelNotification::new(agent_id)
    }

    /// Build the `session/set_mode` request the backend sends after `session/new`
    /// when [`AcpConfig::mode`] is set. ACP §11A: `params:{ "sessionId":<agent id>,
    /// "modeId":<mode> }`, method `session/set_mode` (snake_case).
    ///
    /// Exposed so the wire-golden test can assert the serialized `params` shape
    /// against the SAME value `ensure_session` transmits — not a re-derivation of
    /// the SDK type.
    #[must_use]
    pub fn set_mode_request(
        agent_id: AgentSessionId,
        mode_id: impl Into<String>,
    ) -> SetSessionModeRequest {
        SetSessionModeRequest::new(agent_id, mode_id.into())
    }

    /// Build a `session/set_config_option` request for the advertised config option.
    #[must_use]
    pub fn set_config_option_request(
        agent_id: AgentSessionId,
        config_id: impl Into<String>,
        value: impl Into<String>,
    ) -> SetSessionConfigOptionRequest {
        SetSessionConfigOptionRequest::new(
            agent_id,
            SessionConfigId::new(config_id.into()),
            SessionConfigValueId::new(value.into()),
        )
    }

    #[must_use]
    pub fn set_model_request(
        agent_id: AgentSessionId,
        model_id: impl Into<String>,
    ) -> SetSessionModelRequest {
        SetSessionModelRequest::new(agent_id, model_id)
    }

    async fn set_model(
        cx: &ConnectionTo<Agent>,
        agent_id: &AgentSessionId,
        model_id: &str,
    ) -> Result<(), agent_client_protocol::Error> {
        cx.send_request::<SetSessionModelRequest>(Self::set_model_request(
            agent_id.clone(),
            model_id,
        ))
        .block_task()
        .await?;
        Ok(())
    }

    async fn set_config_option(
        cx: &ConnectionTo<Agent>,
        agent_id: &AgentSessionId,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<SessionConfigOption>, agent_client_protocol::Error> {
        Ok(cx
            .send_request::<SetSessionConfigOptionRequest>(Self::set_config_option_request(
                agent_id.clone(),
                config_id,
                value,
            ))
            .block_task()
            .await?
            .config_options)
    }

    fn error_code_i64(code: ErrorCode) -> i64 {
        i64::from(code.value())
    }

    /// Resolve + apply the configured model against the ACP v1 `config_options`
    /// model selector, and return `(refreshed_options, current_model, applied_model)`.
    ///
    /// A configured model with no advertised model option is operator config drift
    /// → `config_invalid` (fatal mint), listing the advertised values when available.
    async fn configure_model_option(
        cx: &ConnectionTo<Agent>,
        agent_session_id: &AgentSessionId,
        agent_id: &str,
        opts0: &[SessionConfigOption],
        model: Option<&str>,
    ) -> Result<
        (
            Vec<SessionConfigOption>,
            Option<String>,
            Option<String>,
            bool,
        ),
        BridgeError,
    > {
        if let Some((config_id, current, values)) = model_values(opts0) {
            return match Self::resolve_model_or_invalid(agent_id, model, &values)? {
                ModelDecision::Default => {
                    if is_blocked_model(&current) {
                        return Err(BridgeError::config_invalid(format!(
                            "agent {agent_id} current model={current} is blocked by this bridge; configure a non-blocked model"
                        )));
                    }
                    Ok((opts0.to_vec(), Some(current), None, false))
                }
                ModelDecision::Apply(value) => {
                    let replacing_blocked_current = is_blocked_model(&current);
                    let refreshed =
                        Self::set_config_option(cx, agent_session_id, &config_id, &value)
                            .await
                            .map_err(|e| {
                                BridgeError::agent_crashed(format!(
                                    "session/set_config_option({config_id}) rejected: {e}"
                                ))
                            })?;
                    let unconfirmed = refreshed.is_empty();
                    let opts = if unconfirmed {
                        AcpTraceEvent::ModelOptionsMissing.emit();
                        opts0.to_vec()
                    } else {
                        refreshed
                    };
                    let model_current = model_values(&opts).map(|(_, current, _)| current);
                    if replacing_blocked_current && model_current.as_deref() != Some(value.as_str())
                    {
                        return Err(BridgeError::config_invalid(format!(
                            "agent {agent_id} could not confirm model={value} replaced blocked current model={current}; current {}",
                            model_current.as_deref().unwrap_or("unknown")
                        )));
                    }
                    Ok((opts, model_current, Some(value), unconfirmed))
                }
            };
        }

        // No model option advertised: a pinned model is config drift; otherwise skip.
        if let Some(model) = model {
            return Err(BridgeError::config_invalid(format!(
                "agent {agent_id} advertised no model option but model={model} configured"
            )));
        }
        Ok((
            opts0.to_vec(),
            Some("unadvertised".to_string()),
            None,
            false,
        ))
    }

    async fn configure_model_state(
        cx: &ConnectionTo<Agent>,
        agent_session_id: &AgentSessionId,
        agent_id: &str,
        models0: &SessionModelState,
        model: Option<&str>,
        effort: Option<Effort>,
    ) -> Result<(SessionModelState, Option<String>, Option<String>, bool), BridgeError> {
        let values = models0.values();
        let current = models0.current_model_id.clone();
        if model.is_none() && is_blocked_model(&current) {
            return Err(BridgeError::config_invalid(format!(
                "agent {agent_id} current model={current} is blocked by this bridge; configure a non-blocked model"
            )));
        }

        match Self::resolve_model_state_or_invalid(agent_id, model, effort, &current, &values)? {
            ModelDecision::Default => Ok((models0.clone(), Some(current), None, false)),
            ModelDecision::Apply(value) => {
                Self::set_model(cx, agent_session_id, &value)
                    .await
                    .map_err(|e| {
                        BridgeError::agent_crashed(format!(
                            "session/set_model rejected modelId={value}: {e}"
                        ))
                    })?;
                let effort_folded = effort.is_some() && model_id_effort(&value).is_some();
                Ok((
                    models0.clone().with_current(value.clone()),
                    Some(value.clone()),
                    Some(value),
                    effort_folded,
                ))
            }
        }
    }

    /// Validate a configured model against the advertised values, mapping a miss to
    /// a fatal `config_invalid` that lists them (logged/CLI; redacted on the wire).
    fn resolve_model_or_invalid(
        agent_id: &str,
        model: Option<&str>,
        values: &[String],
    ) -> Result<ModelDecision, BridgeError> {
        resolve_model(model, values).map_err(|err| match err {
            ModelResolutionError::Blocked { want, valid } => BridgeError::config_invalid(format!(
                "agent {agent_id} model={want} is blocked by this bridge; valid models: {}",
                valid.join(", ")
            )),
            ModelResolutionError::NotAdvertised(err) => BridgeError::config_invalid(format!(
                "agent {agent_id} model={} is not advertised; valid models: {}",
                err.want,
                err.valid.join(", ")
            )),
        })
    }

    fn resolve_model_state_or_invalid(
        agent_id: &str,
        model: Option<&str>,
        effort: Option<Effort>,
        current: &str,
        values: &[String],
    ) -> Result<ModelDecision, BridgeError> {
        resolve_model_state(model, effort, current, values).map_err(|err| match err {
            ModelResolutionError::Blocked { want, valid } => BridgeError::config_invalid(format!(
                "agent {agent_id} model={want} is blocked by this bridge; valid models: {}",
                valid.join(", ")
            )),
            ModelResolutionError::NotAdvertised(err) => BridgeError::config_invalid(format!(
                "agent {agent_id} model={} is not advertised; valid models: {}",
                err.want,
                err.valid.join(", ")
            )),
        })
    }

    /// Apply model + effort against an advertised surface on a live agent session.
    /// This is the mint-time config sequence lifted so warm reconcile can call the
    /// same code without re-minting. Mint preserves today's permissive effort
    /// behavior; warm requires an exact requested effort apply.
    async fn apply_model_effort(
        cx: &ConnectionTo<Agent>,
        agent_session_id: &AgentSessionId,
        agent_id: &str,
        surface: &ConfigSurface,
        model: Option<&str>,
        effort: Option<Effort>,
        purpose: ApplyPurpose,
    ) -> Result<(ConfigSurface, String), ApplyConfigError> {
        let (
            mut refreshed_opts,
            mut refreshed_models,
            model_current,
            applied_model,
            effort_folded,
            mut model_unconfirmed,
        ) = if let Some(models) = surface.models.as_ref() {
            let (models, current, applied, folded) =
                Self::configure_model_state(cx, agent_session_id, agent_id, models, model, effort)
                    .await
                    .map_err(|err| match err {
                        err @ BridgeError::ConfigInvalid { .. } => {
                            ApplyConfigError::NotAdvertised(err)
                        }
                        err @ BridgeError::AgentCrashed { .. } => ApplyConfigError::Rejected(err),
                        err => ApplyConfigError::Rejected(err),
                    })?;
            (
                surface.opts.clone(),
                Some(models),
                current,
                applied,
                folded.then_some(effort).flatten(),
                false,
            )
        } else {
            let (opts, current, applied, unconfirmed) =
                Self::configure_model_option(cx, agent_session_id, agent_id, &surface.opts, model)
                    .await
                    .map_err(|err| match err {
                        err @ BridgeError::ConfigInvalid { .. } => {
                            ApplyConfigError::NotAdvertised(err)
                        }
                        err @ BridgeError::AgentCrashed { .. } => ApplyConfigError::Rejected(err),
                        err => ApplyConfigError::Rejected(err),
                    })?;
            (
                opts,
                None,
                current,
                applied,
                None,
                if model.is_none() {
                    surface.model_unconfirmed
                } else {
                    unconfirmed
                },
            )
        };

        // PF-9: a WARM reconcile must apply the requested model EXACTLY. The
        // config-option surface can return Ok with stale/unchanged `current`
        // (e.g. empty refreshed opts); at Warm that is NOT an exact apply.
        if matches!(purpose, ApplyPurpose::Warm) {
            if let Some(want) = applied_model.as_deref() {
                if model_current.as_deref() != Some(want) {
                    return Err(ApplyConfigError::NotAdvertised(BridgeError::config_invalid(
                        format!(
                            "warm reconcile: model not applied exactly (requested {want}, current {})",
                            model_current.as_deref().unwrap_or("unknown")
                        ),
                    )));
                }
            }
        }

        let effort_outcome = if let Some(effort) = effort_folded {
            EffortDecision::Apply {
                config_id: "models".to_string(),
                level: effort_level_name(effort).to_string(),
            }
        } else {
            match effort_opt(&refreshed_opts) {
                Some(advertised) => {
                    let decision = resolve_effort(effort, &advertised);
                    match decision {
                        EffortDecision::Unsupported { from } => {
                            AcpTraceEvent::EffortBelowMinimum {
                                advertised_count: AcpTraceEvent::bounded_count(
                                    advertised.levels.len(),
                                ),
                            }
                            .emit();
                            EffortDecision::Unsupported { from }
                        }
                        EffortDecision::Skip => EffortDecision::Skip,
                        decision @ (EffortDecision::Apply { .. }
                        | EffortDecision::FellBack { .. }) => {
                            match Self::apply_effort_walkdown(
                                cx,
                                agent_session_id,
                                agent_id,
                                decision,
                                &advertised.levels,
                            )
                            .await
                            {
                                Ok((decision, refreshed)) => {
                                    if let Some(opts) = refreshed {
                                        if model_unconfirmed
                                            && model_values(&opts).is_some_and(|(_, current, _)| {
                                                !is_blocked_model(&current)
                                            })
                                        {
                                            model_unconfirmed = false;
                                        }
                                        refreshed_opts = opts;
                                    }
                                    decision
                                }
                                Err(err) => {
                                    if matches!(purpose, ApplyPurpose::Warm) {
                                        return Err(ApplyConfigError::Rejected(err));
                                    }
                                    EffortDecision::Skip
                                }
                            }
                        }
                    }
                }
                None => {
                    if effort.is_some() {
                        AcpTraceEvent::EffortOptionMissing.emit();
                    }
                    EffortDecision::Skip
                }
            }
        };
        if matches!(purpose, ApplyPurpose::Mint)
            && effort.is_some()
            && surface.supports_effort_model_ids()
            && matches!(effort_outcome, EffortDecision::Skip)
        {
            AcpTraceEvent::MintEffortDropped {
                advertised_count: AcpTraceEvent::bounded_count(
                    surface
                        .models
                        .as_ref()
                        .map(|models| models.available_models.len())
                        .unwrap_or_default(),
                ),
            }
            .emit();
        }

        let model_current_for_log = model_current.as_deref().unwrap_or("unknown");
        AcpTraceEvent::ConfigResolved {
            effort_applied: matches!(effort_outcome, EffortDecision::Apply { .. }),
            fell_back: matches!(effort_outcome, EffortDecision::FellBack { .. }),
        }
        .emit();

        if matches!(purpose, ApplyPurpose::Warm) && effort.is_some() {
            if model.is_some()
                && surface.models.is_none()
                && model_values(&refreshed_opts).map(|(_, current, _)| current) != model_current
            {
                return Err(ApplyConfigError::NotAdvertised(
                    BridgeError::config_invalid(format!(
                        "agent {agent_id} did not retain requested model"
                    )),
                ));
            }
            match &effort_outcome {
                EffortDecision::Apply { level, .. }
                    if effort_folded.is_some()
                        || crate::model_effort::effort_current(&refreshed_opts).as_ref()
                            == Some(level) => {}
                EffortDecision::Apply { .. }
                | EffortDecision::Skip
                | EffortDecision::FellBack { .. }
                | EffortDecision::Unsupported { .. } => {
                    return Err(ApplyConfigError::NotAdvertised(
                        BridgeError::config_invalid(format!(
                            "agent {agent_id} did not apply requested effort exactly"
                        )),
                    ));
                }
            }
        }

        Ok((
            ConfigSurface::new(refreshed_opts, refreshed_models.take())
                .with_model_unconfirmed(model_unconfirmed),
            model_current_for_log.to_string(),
        ))
    }

    async fn apply_effort_walkdown(
        cx: &ConnectionTo<Agent>,
        agent_session_id: &AgentSessionId,
        _agent_id: &str,
        initial: EffortDecision,
        advertised_levels: &[String],
    ) -> Result<(EffortDecision, Option<Vec<SessionConfigOption>>), BridgeError> {
        let (config_id, requested_from, mut level) = match initial {
            EffortDecision::Apply { config_id, level } => (config_id, level.clone(), level),
            EffortDecision::FellBack {
                config_id,
                from,
                to,
            } => {
                AcpTraceEvent::EffortFallback.emit();
                (config_id, from, to)
            }
            EffortDecision::Skip => return Ok((EffortDecision::Skip, None)),
            EffortDecision::Unsupported { from } => {
                return Ok((EffortDecision::Unsupported { from }, None));
            }
        };

        loop {
            match Self::set_config_option(cx, agent_session_id, &config_id, &level).await {
                Ok(refreshed) => {
                    if level == requested_from {
                        return Ok((EffortDecision::Apply { config_id, level }, Some(refreshed)));
                    }
                    return Ok((
                        EffortDecision::FellBack {
                            config_id,
                            from: requested_from,
                            to: level,
                        },
                        Some(refreshed),
                    ));
                }
                Err(e) => {
                    let code = Self::error_code_i64(e.code);
                    if !is_unsupported_effort_error(code, &e.message, e.data.as_ref()) {
                        AcpTraceEvent::EffortRequestRejected { rpc_code: code }.emit();
                        return Err(BridgeError::agent_crashed(format!(
                            "session/set_config_option({config_id}) rejected: {e}"
                        )));
                    }

                    let Some(next) = Self::next_lower_effort(&level, advertised_levels) else {
                        AcpTraceEvent::EffortWalkdownExhausted { rpc_code: code }.emit();
                        return Ok((
                            EffortDecision::Unsupported {
                                from: requested_from,
                            },
                            None,
                        ));
                    };
                    AcpTraceEvent::EffortWalkdownRetry { rpc_code: code }.emit();
                    level = next;
                }
            }
        }
    }

    fn next_lower_effort(current: &str, advertised_levels: &[String]) -> Option<String> {
        let current_rank = EFFORT_ORDER.iter().position(|level| *level == current)?;
        EFFORT_ORDER[..current_rank]
            .iter()
            .rev()
            .find(|candidate| {
                advertised_levels
                    .iter()
                    .any(|level| level.as_str() == **candidate)
            })
            .map(|level| (*level).to_string())
    }

    /// **Production** constructor: spawn `cmd args` as a `OwnedProcessTreeV1` child
    /// (its own process group, tested SIGTERM→SIGKILL reaping) and drive the
    /// ACP connection over its stdin/stdout with raw-frame uniqueness validation.
    ///
    /// This is `OwnedProcessTreeV1` + `connect(Lines)`: process lifecycle stays
    /// with `OwnedProcessTreeV1`; protocol drive is the shared `connect` core.
    pub async fn spawn(cmd: &str, args: &[&str], config: AcpConfig) -> Result<Self, BridgeError> {
        if let Some(route) = config.process_flight_route_v3.clone() {
            return Self::spawn_with_durable_process_flight_attempt_v3(
                cmd,
                args,
                config,
                route.attempt.as_ref(),
                route.generation,
                route.owner,
            )
            .await;
        }
        Self::spawn_observed(
            cmd,
            args,
            config,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
        )
        .await
    }

    /// Nearest in-scope production attempt route for V3. The upstream
    /// `AutomaticR2f1b` admission consumer remains deliberately unreachable
    /// until slice 4; once armed, it must create one `attempt` value and reuse
    /// it for every generation in that attempt. This method binds one exact
    /// generation flight from that route and hands the same value to the
    /// flight-owning spawn constructor below.
    pub async fn spawn_with_durable_process_flight_attempt_v3(
        cmd: &str,
        args: &[&str],
        config: AcpConfig,
        attempt: &DurableProcessFlightAttemptV3,
        generation: String,
        owner: ResourceFlightOwnerV1,
    ) -> Result<Self, BridgeError> {
        let process_flight = attempt
            .bind_generation(generation, owner)
            .map_err(|error| {
                BridgeError::agent_crashed(format!(
                    "ACP durable process-flight binding failed: {error}"
                ))
            })?;
        Self::spawn_with_durable_process_flight_v3(cmd, args, config, process_flight).await
    }

    /// Production V3 constructor. The caller supplies the attempt-owned
    /// registry and durable file journal through `process_flight`; ACP owns and
    /// joins that exact process capability after spawn.
    pub async fn spawn_with_durable_process_flight_v3(
        cmd: &str,
        args: &[&str],
        config: AcpConfig,
        process_flight: DurableProcessFlightV3,
    ) -> Result<Self, BridgeError> {
        Self::spawn_observed_with_process_flight(
            cmd,
            args,
            config,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
            None,
            None,
            false,
            Some(process_flight),
        )
        .await
    }

    pub async fn spawn_observed(
        cmd: &str,
        args: &[&str],
        config: AcpConfig,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<Self, BridgeError> {
        Self::spawn_observed_with_container_controller(cmd, args, config, observer, None).await
    }

    /// Bridge-owned production seam for retaining the public legacy
    /// `ContainerReap` shape while joining a typed runtime-removal attempt.
    #[doc(hidden)]
    pub async fn spawn_observed_with_container_controller(
        cmd: &str,
        args: &[&str],
        config: AcpConfig,
        observer: Arc<dyn DiagnosticObserver>,
        container_controller: Option<ReapController>,
    ) -> Result<Self, BridgeError> {
        Self::spawn_observed_with_container_controller_and_pinned_cwd(
            cmd,
            args,
            config,
            observer,
            container_controller,
            None,
            false,
        )
        .await
    }

    /// Guarded host-smoke seam: start the adapter with its process cwd bound to a pinned directory
    /// descriptor. The parent stays close-on-exec; Linux may retain only the child's forked copy so
    /// `/proc/self/fd/N` remains a valid absolute ACP cwd.
    #[doc(hidden)]
    pub async fn spawn_observed_with_container_controller_and_pinned_cwd(
        cmd: &str,
        args: &[&str],
        config: AcpConfig,
        observer: Arc<dyn DiagnosticObserver>,
        container_controller: Option<ReapController>,
        pinned_cwd_fd: Option<std::os::fd::RawFd>,
        retain_pinned_cwd_fd_after_exec: bool,
    ) -> Result<Self, BridgeError> {
        let process_flight = config
            .process_flight_route_v3
            .as_ref()
            .map(|route| {
                route
                    .attempt
                    .bind_generation(route.generation.clone(), route.owner.clone())
                    .map_err(|error| {
                        BridgeError::agent_crashed(format!(
                            "ACP durable process-flight binding failed: {error}"
                        ))
                    })
            })
            .transpose()?;
        Self::spawn_observed_with_process_flight(
            cmd,
            args,
            config,
            observer,
            container_controller,
            pinned_cwd_fd,
            retain_pinned_cwd_fd_after_exec,
            process_flight,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_observed_with_process_flight(
        cmd: &str,
        args: &[&str],
        config: AcpConfig,
        observer: Arc<dyn DiagnosticObserver>,
        container_controller: Option<ReapController>,
        pinned_cwd_fd: Option<std::os::fd::RawFd>,
        retain_pinned_cwd_fd_after_exec: bool,
        process_flight: Option<DurableProcessFlightV3>,
    ) -> Result<Self, BridgeError> {
        // `cmd` is the actual process program. For sandboxed entries it is the
        // runtime (for example Docker), while adapter provenance must remain
        // bound to the configured inner executable.
        let config = AcpConfig {
            adapter_command: config.adapter_command.or_else(|| Some(cmd.to_string())),
            ..config
        };
        let redactor = config.diagnostic_redactor.clone();
        let lifecycle = AcpLifecycle::new(observer.clone(), redactor.clone(), None);
        lifecycle
            .record(
                DiagnosticPhase::Spawn,
                PhaseStatus::Started,
                None,
                None,
                None,
            )
            .await?;
        // Controller for the SPAWN-FAILURE path (Site A). Starting the local `docker run` client does
        // not prove its named container crossed the runtime start boundary; the production controller
        // supplies that exact-name evidence and owns the one bounded reap when no backend is published.
        let container_controller = container_controller.or_else(|| {
            config
                .container
                .as_ref()
                .map(ContainerReap::legacy_controller)
        });
        let process = if let Some(process_flight) = process_flight {
            OwnedProcessTreeV1::spawn_with_durable_flight_v3(
                cmd,
                args,
                None,
                redactor.clone(),
                pinned_cwd_fd,
                retain_pinned_cwd_fd_after_exec,
                &config.child_env_remove,
                process_flight,
            )
        } else {
            OwnedProcessTreeV1::spawn_with_stderr_redactor_pinned_cwd_and_env_removals(
                cmd,
                args,
                None,
                redactor.clone(),
                pinned_cwd_fd,
                retain_pinned_cwd_fd_after_exec,
                &config.child_env_remove,
            )
        };
        let supervised = match process {
            Ok(supervised) => supervised,
            Err(error) => {
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::Spawn,
                        None,
                        DiagnosticFailureClass::AgentProcess,
                        FailureDisposition::RetrySameTarget,
                        "acp.spawn.failed",
                        "ACP agent process failed to start",
                        Some(error.to_string()),
                        false,
                        None,
                        None,
                        None,
                    )
                    .await)
            }
        };
        // Establish cancellation-safe cleanup ownership before the first post-spawn await. The guard
        // remains armed until a complete backend receives the process and the shared controller.
        let mut unpublished =
            UnpublishedContainerSpawn::new(supervised, container_controller.clone());
        let handshake_deadline = tokio::time::Instant::now() + config.handshake_timeout;
        let stderr_ring = unpublished.supervised_mut().stderr_ring();
        let stderr_cursor = stderr_ring.origin();
        let lifecycle = AcpLifecycle::new(
            observer.clone(),
            redactor,
            Some((stderr_ring.clone(), stderr_cursor)),
        );
        // Everything after the local child starts: any error leaves no backend owner, so the outer
        // path terminates that exact client and joins its exact named-container reap before returning.
        let result: Result<Self, SpawnObservedFailure> = async {
            let (stdin, stdout) = {
                let mut child = unpublished.supervised_mut().child_mut();
                (child.stdin.take(), child.stdout.take())
            };
            let stdin = match stdin {
                Some(stdin) => stdin,
                None => {
                    return Err(SpawnObservedFailure::Bridge(
                        lifecycle
                            .failure(
                                DiagnosticPhase::Spawn,
                                None,
                                DiagnosticFailureClass::AgentProcess,
                                FailureDisposition::RetrySameTarget,
                                "acp.spawn.stdin_unavailable",
                                "ACP agent stdin was unavailable after spawn",
                                None,
                                false,
                                None,
                                None,
                                None,
                            )
                            .await,
                    ))
                }
            };
            let stdout = match stdout {
                Some(stdout) => stdout,
                None => {
                    return Err(SpawnObservedFailure::Bridge(
                        lifecycle
                            .failure(
                                DiagnosticPhase::Spawn,
                                None,
                                DiagnosticFailureClass::AgentProcess,
                                FailureDisposition::RetrySameTarget,
                                "acp.spawn.stdout_unavailable",
                                "ACP agent stdout was unavailable after spawn",
                                None,
                                false,
                                None,
                                None,
                                None,
                            )
                            .await,
                    ))
                }
            };
            if let Err(failure) = await_container_start(
                container_controller.as_ref(),
                unpublished.supervised_mut(),
                handshake_deadline,
            )
            .await
            {
                return Err(SpawnObservedFailure::ContainerStart(failure));
            }
            // Validate raw JSON object-member uniqueness before the ACP SDK
            // deserializes error data into `serde_json::Value` (which otherwise
            // collapses duplicate keys). The crate uses `futures` async-io; our
            // child uses tokio pipes, so adapt them with tokio-util compat.
            let transport = validated_acp_transport(stdin.compat_write(), stdout.compat());
            lifecycle
                .record(
                    DiagnosticPhase::Spawn,
                    PhaseStatus::Completed,
                    None,
                    None,
                    None,
                )
                .await?;
            Self::connect_observed_after(
                transport,
                config,
                container_controller,
                observer,
                Some(DiagnosticPhase::Spawn),
                Some((stderr_ring.clone(), stderr_cursor)),
                Some(handshake_deadline),
            )
            .await
            .map_err(SpawnObservedFailure::Bridge)
        }
        .await;
        match result {
            Ok(mut backend) => {
                // `supervised` (the process-group owner) MUST live for the whole backend lifetime:
                // `kill_on_drop(true)` would SIGKILL the child the instant it dropped, killing the
                // event-loop task's pipes. Hold it on the backend.
                *backend.supervised.lock().expect("supervised lock") = Some(unpublished.publish());
                backend.stderr_ring = Some(stderr_ring);
                Ok(backend)
            }
            Err(SpawnObservedFailure::Bridge(error)) => {
                let _cleanup_failure = unpublished.settle().await;
                Err(error)
            }
            Err(SpawnObservedFailure::ContainerStart(failure)) => {
                let cause = unpublished.settle().await.map(|reap_failure| {
                    format!("container cleanup failed: {}", reap_failure.code())
                });
                Err(lifecycle
                    .failure(
                        DiagnosticPhase::Spawn,
                        None,
                        DiagnosticFailureClass::ContainerRuntime,
                        FailureDisposition::ContainerFallbackCandidate,
                        failure.code(),
                        failure.summary(),
                        cause,
                        false,
                        None,
                        None,
                        None,
                    )
                    .await)
            }
        }
    }

    /// **Transport-generic** core constructor. Accepts any SDK transport, so
    /// in-process fake-agent unit tests can pass `Channel::duplex()`.
    ///
    /// Starts the connection event loop in a dedicated task, captures a clone of
    /// the `ConnectionTo<Agent>` handle, then runs `initialize`.
    pub async fn connect(
        transport: impl ConnectTo<Client> + 'static,
        config: AcpConfig,
    ) -> Result<Self, BridgeError> {
        Self::connect_observed(
            transport,
            config,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
        )
        .await
    }

    pub async fn connect_observed(
        transport: impl ConnectTo<Client> + 'static,
        config: AcpConfig,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<Self, BridgeError> {
        Self::connect_observed_after(transport, config, None, observer, None, None, None).await
    }

    async fn connect_observed_after(
        transport: impl ConnectTo<Client> + 'static,
        config: AcpConfig,
        container_controller: Option<ReapController>,
        observer: Arc<dyn DiagnosticObserver>,
        last_completed_before_initialize: Option<DiagnosticPhase>,
        stderr: Option<(ProcessStderrRing, ProcessStderrCursor)>,
        handshake_deadline: Option<tokio::time::Instant>,
    ) -> Result<Self, BridgeError> {
        if config.pre_authenticated && config.auth_method.is_some() {
            return Err(BridgeError::config_invalid(
                "pre_authenticated=true cannot be combined with auth_method",
            ));
        }
        let lifecycle = AcpLifecycle::new(observer, config.diagnostic_redactor.clone(), stderr);
        let (cx_tx, cx_rx) = oneshot::channel::<ConnectionTo<Agent>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        // Per-turn chunk routing registry, shared between the notification
        // handler (below) and `prompt` (which registers/unregisters senders).
        let updates: UpdateRegistry = Arc::new(StdMutex::new(HashMap::new()));
        let updates_handler = Arc::clone(&updates);
        let terminal_tombstones: EvidenceTombstones = Arc::new(StdMutex::new(HashMap::new()));
        let tombstones_handler = Arc::clone(&terminal_tombstones);

        // Active policy engine for reverse `session/request_permission` requests.
        // Default = auto-approve (deployed 3a policy); `with_policy` swaps the
        // inner `Arc` later. Shared with the permission handler below so the
        // handler always reads the CURRENT engine.
        let policy: PolicyHandle = Arc::new(StdMutex::new(
            Arc::new(AutoApprovePolicy) as Arc<dyn PolicyEngine>
        ));
        let policy_handler = Arc::clone(&policy);
        let updates_perm_handler = Arc::clone(&updates);
        let permission_registry: PermissionRegistryHandle = Arc::new(StdMutex::new(None));
        let registry_perm_handler = Arc::clone(&permission_registry);
        let perm_timeout_ms = Arc::new(AtomicU64::new(120_000));
        let perm_timeout_handler = Arc::clone(&perm_timeout_ms);

        // The event loop owns a long-lived task. `main_fn` publishes a clone of
        // `cx` and then parks on `shutdown_rx` so the connection stays open for
        // the lifetime of the backend (returning from `main_fn` would close it).
        tokio::spawn(async move {
            let builder = Client
                .v1()
                .name("a2a-bridge")
                // `session/update` fan-in. This runs ON the event loop, so it
                // must NEVER call `cx`/block — it only routes a chunk to the
                // matching turn's mpsc and returns. Unmodeled `SessionUpdate`
                // variants are dropped (tolerant reader). A `send` failure
                // (receiver gone: turn already ended) is ignored.
                .on_receive_notification(
                    move |notif: SessionNotification, _cx| {
                        let updates = Arc::clone(&updates_handler);
                        let tombstones = Arc::clone(&tombstones_handler);
                        async move {
                            let session_id = notif.session_id.clone();
                            let mut prefix_state = None;
                            let mut terminal_state = None;
                            let mut progress = None;
                            if let Ok(map) = updates.lock() {
                                if let Some(route) = map.get(&session_id) {
                                    // Every frame on the route, including terminal-evidence
                                    // and prefix-control frames handled below.
                                    route.watch.observe_update(&notif.update);
                                    prefix_state = route.prefix_attestation.clone();
                                    terminal_state = route.terminal_evidence.clone();
                                    progress = Some(Arc::clone(&route.activity));
                                }
                            }

                            if let Some(state) = &terminal_state {
                                if let Some(binding) = state.binding() {
                                    if let Some(parsed) =
                                        Self::parse_terminal_evidence_notification(&notif, &binding)
                                    {
                                        match parsed {
                                            Ok(envelope) => {
                                                let advance = u64::from(envelope.sequence);
                                                let accepted = state.accept(envelope);
                                                if matches!(
                                                    accepted,
                                                    bridge_core::terminal_evidence::EvidenceAcceptance::Accepted
                                                        | bridge_core::terminal_evidence::EvidenceAcceptance::IdenticalReplay
                                                ) {
                                                    if let Some(progress) = &progress {
                                                        let _ = progress.recorder.record(
                                                            AttemptPhase::Adapter,
                                                            ActivityReason::ProducerTerminal,
                                                            advance,
                                                        );
                                                    }
                                                }
                                            }
                                            Err(disposition) => state.reject(disposition),
                                        }
                                        return Ok(());
                                    }
                                }
                            }

                            let tombstone_match = tombstones.lock().ok().and_then(|tombstones| {
                                matching_terminal_tombstone(&tombstones, &session_id, &notif)
                            });
                            if let Some((sink, parsed)) = tombstone_match {
                                match parsed {
                                    Ok(envelope) => {
                                        let _ = sink.accept(envelope);
                                    }
                                    Err(disposition) => sink.reject(disposition),
                                }
                                return Ok(());
                            }

                            if let Some(state) = &prefix_state {
                                if let Some(status) =
                                    Self::parse_prefix_control_notification(&notif, state)
                                {
                                    // Record atomically with route liveness: the
                                    // driver removes the route (under this same
                                    // lock) before closing the drain and
                                    // classifying, so a record can only land
                                    // while classification has not begun. A frame
                                    // whose route is already gone arrived after
                                    // the turn's terminal response (the dispatch
                                    // loop is serial and FIFO) and is dropped as
                                    // post-terminal.
                                    if let Ok(map) = updates.lock() {
                                        let live = map
                                            .get(&session_id)
                                            .and_then(|route| route.prefix_attestation.as_ref())
                                            .is_some_and(|current| {
                                                Arc::ptr_eq(&current.observed, &state.observed)
                                            });
                                        if live {
                                            state.record_control(status);
                                        } else {
                                            AcpTraceEvent::PostTerminalControlFrameDropped.emit();
                                        }
                                    }
                                    return Ok(());
                                }
                            }

                            if let (Some(progress), Some(length)) =
                                (progress.as_ref(), Self::thought_delta_len(&notif))
                            {
                                progress.thought(length);
                                return Ok(());
                            }

                            // Map rich updates first by borrow, then fall back to the
                            // value-consuming text/usage mapper. This handler stays
                            // try-send only: rich sink writes happen in the off-loop
                            // stream driver.
                            let te = if let Some(kind) = Self::map_session_update_rich(&notif) {
                                Some(TurnEvent::Rich(kind))
                            } else {
                                match Self::map_session_update(notif) {
                                    Some(Update::Text(text)) => Some(TurnEvent::Text(text)),
                                    Some(Update::FinalAnswer(text)) => Some(TurnEvent::FinalAnswer(text)),
                                    Some(Update::Usage(snap)) => Some(TurnEvent::Usage(snap)),
                                    _ => None, // unmodeled / non-text (tolerant reader)
                                }
                            };
                            if let Some(te) = te {
                                // Plain get + non-blocking send under a
                                // std::Mutex: no await is held across the lock.
                                if let Ok(map) = updates.lock() {
                                    if let Some(route) = map.get(&session_id) {
                                        match &te {
                                            TurnEvent::Text(text)
                                            | TurnEvent::FinalAnswer(text) => route.activity.message(text.len()),
                                            TurnEvent::Usage(usage) => {
                                                route.activity.usage(usage);
                                            }
                                            TurnEvent::Rich(
                                                kind @ (OrchEventKind::ToolCall { .. }
                                                | OrchEventKind::ToolCallUpdate { .. }),
                                            ) => route.activity.tool_transition(kind),
                                            _ => {}
                                        }
                                        let _ = route.tx.send(te);
                                    }
                                }
                            }
                            // else: ignore unmodeled SessionUpdate variants /
                            // non-text chunk content (tolerant reader).
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                // Reverse `session/request_permission`. A real ACP agent (e.g.
                // codex-acp) issues this BACK to us mid-turn. CRITICAL: SDK request
                // handlers run ON the dispatch loop and BLOCK all further message
                // processing while they `await`. So we MUST NOT decide-and-respond
                // inline — a slow policy (or merely holding the loop) would stall the
                // in-flight `session/cancel`, the next `agent_message_chunk`, and the
                // `PromptResponse`, deadlocking the turn. Instead we OFFLOAD the
                // decide+respond to a `cx.spawn` task (the `Responder` is `Send` and
                // moves into it) and RETURN immediately, freeing the loop to keep
                // dispatching. The decide itself is the sync `PolicyEngine::decide`.
                .on_receive_request(
                    move |req: RequestPermissionRequest,
                          responder: agent_client_protocol::v1::Responder<
                        RequestPermissionResponse,
                    >,
                          cx: ConnectionTo<Agent>| {
                        let policy = Arc::clone(&policy_handler);
                        let updates = Arc::clone(&updates_perm_handler);
                        let registry_handler = Arc::clone(&registry_perm_handler);
                        let timeout_handler = Arc::clone(&perm_timeout_handler);
                        async move {
                            let mut turn_meta = None;
                            let mut cancelled = None;
                            let mut pending_permission = None;
                            if let Ok(map) = updates.lock() {
                                if let Some(route) = map.get(&req.session_id) {
                                    pending_permission = Some(route.watch.permission_arrived());
                                    turn_meta = route.turn_meta.clone();
                                    cancelled = Some(route.cancelled.clone());
                                }
                            }
                            let registry = registry_handler.lock().ok().and_then(|r| r.clone());
                            let timeout_ms = timeout_handler.load(Ordering::Relaxed);

                            // Offload so the dispatch loop is NOT blocked. The
                            // spawned task owns the `Responder` and answers from there.
                            cx.spawn(async move {
                                // Released when the resolution below ends, on every path.
                                let pending_permission = pending_permission;
                                let outcome = Self::resolve_permission_outcome(
                                    &policy,
                                    registry.as_ref(),
                                    turn_meta,
                                    cancelled,
                                    timeout_ms,
                                    &req,
                                )
                                .await;
                                drop(pending_permission);
                                // Ignore a `respond` error (peer gone / turn ended):
                                // returning `Err` from a `cx.spawn` task would shut the
                                // whole connection down, which a lost reply must not do.
                                let _ = responder.respond(RequestPermissionResponse::new(outcome));
                                Ok(())
                            })?;
                            // Return PROMPTLY — the loop keeps dispatching.
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                );

            // fs/terminal UNSUPPORTED. We advertise NO fs/terminal client
            // capabilities at `initialize`, so a CONFORMANT agent never sends these.
            // But a non-conformant agent might — and (verified against this SDK
            // version, 1.0.1) an UNREGISTERED inbound request is NOT auto-replied by
            // the default dispatch: it is silently dropped, hanging the agent's
            // `block_task` forever. So we register explicit reject handlers that
            // immediately answer `method_not_found`, keeping the agent unblocked and
            // the loop running. Each handler is trivial + synchronous, so it never
            // stalls the loop.
            let builder = reject_unsupported!(builder;
                ReadTextFileRequest => ReadTextFileResponse,
                WriteTextFileRequest => WriteTextFileResponse,
                CreateTerminalRequest => CreateTerminalResponse,
                TerminalOutputRequest => TerminalOutputResponse,
                ReleaseTerminalRequest => ReleaseTerminalResponse,
                WaitForTerminalExitRequest => WaitForTerminalExitResponse,
                KillTerminalRequest => KillTerminalResponse,
            );

            let _ = builder
                .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
                    // Hand a clone back to the AcpBackend; ignore send errors
                    // (receiver dropped => backend gone => nothing to drive).
                    let _ = cx_tx.send(cx.clone());
                    // Park until the backend signals shutdown (or is dropped).
                    let _ = shutdown_rx.await;
                    Ok(())
                })
                .await;
        });

        // One deadline bounds transport connect, initialize, and authenticate,
        // while each await is observed separately so a timeout cannot be
        // mislabeled as a later phase.
        let deadline = handshake_deadline
            .unwrap_or_else(|| tokio::time::Instant::now() + config.handshake_timeout);
        let auth_method_cfg = config.auth_method.clone();
        let pre_authenticated = config.pre_authenticated;
        lifecycle
            .record(
                DiagnosticPhase::Initialize,
                PhaseStatus::Started,
                None,
                None,
                None,
            )
            .await?;
        let cx = match tokio::time::timeout_at(deadline, cx_rx).await {
            Err(_) => {
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::Initialize,
                        last_completed_before_initialize,
                        DiagnosticFailureClass::Timeout,
                        FailureDisposition::RetrySameTarget,
                        "acp.initialize.timeout",
                        "ACP initialize handshake timed out",
                        None,
                        false,
                        None,
                        None,
                        None,
                    )
                    .await)
            }
            Ok(Err(error)) => {
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::Initialize,
                        last_completed_before_initialize,
                        DiagnosticFailureClass::Transport,
                        FailureDisposition::RetrySameTarget,
                        "acp.initialize.connection_closed",
                        "ACP transport closed before initialize",
                        Some(error.to_string()),
                        false,
                        None,
                        None,
                        None,
                    )
                    .await)
            }
            Ok(Ok(cx)) => cx,
        };

        let initialize = cx.send_request(Self::initialize_request()).block_task();
        let resp: InitializeResponse = match tokio::time::timeout_at(deadline, initialize).await {
            Err(_) => {
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::Initialize,
                        last_completed_before_initialize,
                        DiagnosticFailureClass::Timeout,
                        FailureDisposition::RetrySameTarget,
                        "acp.initialize.timeout",
                        "ACP initialize handshake timed out",
                        None,
                        false,
                        None,
                        None,
                        None,
                    )
                    .await)
            }
            Ok(Err(error)) => {
                AcpTraceEvent::InitializeFailed.emit();
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::Initialize,
                        last_completed_before_initialize,
                        DiagnosticFailureClass::Transport,
                        FailureDisposition::RetrySameTarget,
                        "acp.initialize.transport",
                        "ACP initialize request failed",
                        Some(error.to_string()),
                        false,
                        None,
                        None,
                        None,
                    )
                    .await);
            }
            Ok(Ok(resp)) => resp,
        };
        lifecycle
            .record(
                DiagnosticPhase::Initialize,
                PhaseStatus::Completed,
                None,
                None,
                None,
            )
            .await?;

        let advertised: Vec<String> = resp
            .auth_methods
            .iter()
            .map(|method| method.id().0.to_string())
            .collect();
        let chosen = Self::choose_auth_method(auth_method_cfg.as_deref(), &resp.auth_methods);
        let auth_evidence = if pre_authenticated {
            AuthenticationEvidenceInput::PreAuthenticated {
                advertised_method_ids: advertised.clone(),
            }
        } else if let Some(configured_id) = auth_method_cfg.clone() {
            AuthenticationEvidenceInput::ConfiguredMethod {
                advertised: advertised.iter().any(|id| id == &configured_id),
                configured_id,
            }
        } else if let Some(method) = chosen.as_ref() {
            AuthenticationEvidenceInput::SelectedAdvertisedMethod {
                selected_id: method.0.to_string(),
            }
        } else {
            AuthenticationEvidenceInput::NoMethodsAdvertised
        };
        lifecycle
            .record(
                DiagnosticPhase::Authenticate,
                PhaseStatus::Started,
                None,
                None,
                Some(auth_evidence.clone()),
            )
            .await?;

        if pre_authenticated {
            AcpTraceEvent::PreAuthenticated {
                advertised_count: AcpTraceEvent::bounded_count(advertised.len()),
            }
            .emit();
            lifecycle
                .record(
                    DiagnosticPhase::Authenticate,
                    PhaseStatus::Skipped,
                    None,
                    Some("acp.auth.pre_authenticated"),
                    Some(auth_evidence),
                )
                .await?;
        } else if let Some(method_id) = chosen {
            if auth_method_cfg.is_some() && !advertised.iter().any(|id| id == method_id.0.as_ref())
            {
                AcpTraceEvent::AuthMethodMismatch {
                    advertised_count: AcpTraceEvent::bounded_count(advertised.len()),
                }
                .emit();
            }
            let authenticate = cx
                .send_request(AuthenticateRequest::new(method_id))
                .block_task();
            match tokio::time::timeout_at(deadline, authenticate).await {
                Err(_) => {
                    return Err(lifecycle
                        .failure(
                            DiagnosticPhase::Authenticate,
                            Some(DiagnosticPhase::Initialize),
                            DiagnosticFailureClass::Timeout,
                            FailureDisposition::RetrySameTarget,
                            "acp.authenticate.timeout",
                            "ACP authenticate request timed out",
                            None,
                            false,
                            None,
                            None,
                            Some(auth_evidence),
                        )
                        .await)
                }
                Ok(Err(error)) => {
                    return Err(lifecycle
                        .failure(
                            DiagnosticPhase::Authenticate,
                            Some(DiagnosticPhase::Initialize),
                            DiagnosticFailureClass::Authentication,
                            FailureDisposition::Fatal,
                            "acp.authenticate.rejected",
                            "ACP authentication failed",
                            Some(error.to_string()),
                            false,
                            None,
                            None,
                            Some(auth_evidence),
                        )
                        .await)
                }
                Ok(Ok(_)) => {
                    lifecycle
                        .record(
                            DiagnosticPhase::Authenticate,
                            PhaseStatus::Completed,
                            None,
                            None,
                            Some(auth_evidence),
                        )
                        .await?;
                }
            }
        } else {
            lifecycle
                .record(
                    DiagnosticPhase::Authenticate,
                    PhaseStatus::Skipped,
                    None,
                    Some("acp.auth.no_methods_advertised"),
                    Some(auth_evidence),
                )
                .await?;
        }

        let terminal_evidence_capability = terminal_evidence_capability_from_initialize(&resp);
        let prefix_attestation_capability = match config.prefix_attestation_transport {
            PrefixAttestationTransport::PackagedCodexAcpAttested => {
                match tokio::time::timeout_at(
                    deadline,
                    cx.send_request(PrefixCapabilitiesRequest {}).block_task(),
                )
                .await
                {
                    Ok(Ok(resp))
                        if resp.protocol_version == 1
                            && resp.issuer_id == ATTESTED_PREFIX_ISSUER_V1 =>
                    {
                        PrefixAttestationCapability::codex_commit_marker_v1()
                    }
                    _ => PrefixAttestationCapability::unsupported(
                        CapabilityUnavailableReason::ProtocolDowngrade,
                    ),
                }
            }
            PrefixAttestationTransport::Unsupported => PrefixAttestationCapability::unsupported(
                CapabilityUnavailableReason::BackendDeclaredIncapable,
            ),
        };
        if let PrefixAttestationCapability::Unsupported { reason } = &prefix_attestation_capability
        {
            let code = match reason {
                CapabilityUnavailableReason::BackendDeclaredIncapable => {
                    "acp.prefix_attestation.backend_declared_incapable"
                }
                CapabilityUnavailableReason::ProtocolDowngrade => {
                    "acp.prefix_attestation.protocol_downgrade"
                }
            };
            lifecycle
                .record(
                    DiagnosticPhase::Initialize,
                    PhaseStatus::Started,
                    None,
                    Some("acp.prefix_attestation.capability_probe"),
                    None,
                )
                .await?;
            lifecycle
                .record(
                    DiagnosticPhase::Initialize,
                    PhaseStatus::Skipped,
                    None,
                    Some(code),
                    None,
                )
                .await?;
        }

        let container_reap = container_controller.or_else(|| {
            config
                .container
                .as_ref()
                .map(ContainerReap::legacy_controller)
        });
        Ok(Self {
            opencode_adapter: config
                .adapter_command
                .as_deref()
                .is_some_and(is_opencode_adapter),
            conn: Some(AcpConn {
                cx,
                agent_capabilities: resp.agent_capabilities,
                auth_methods: resp.auth_methods,
                _shutdown: shutdown_tx,
                updates,
                terminal_tombstones,
                live_turns: LiveTurns::default(),
            }),
            supervised: Arc::new(StdMutex::new(None)),
            stderr_ring: None,
            config: Some(config),
            container_reap,
            reaped: Arc::new(AtomicBool::new(false)),
            unavailable: Arc::new(AtomicBool::new(false)),
            dispatch_gate: Arc::new(StdMutex::new(())),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            session_catalogs: Arc::new(StdMutex::new(HashMap::new())),
            delivered_redaction_values: Arc::new(StdMutex::new(HashSet::new())),
            session_cfg: Arc::new(StdMutex::new(HashMap::new())),
            pending_turn_meta: StdMutex::new(HashMap::new()),
            pending_turn_liveness: StdMutex::new(HashMap::new()),
            prefix_attestation_capability,
            terminal_evidence_capability,
            policy,
            permission_registry,
            perm_timeout_ms,
            #[cfg(test)]
            prompt_snapshot_hook: StdMutex::new(None),
            #[cfg(test)]
            prompt_entry_hook: StdMutex::new(None),
            #[cfg(test)]
            before_process_redactor_hook: StdMutex::new(None),
            #[cfg(test)]
            fail_deferred_cancel_send: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            fail_cancel_send: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            fail_process_owner_attach: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            fail_process_owner_detach: Arc::new(AtomicBool::new(false)),
        })
    }

    const CHATGPT_AUTH_IDS: &'static [&'static str] = &["chat-gpt", "chatgpt"];

    fn choose_auth_method(
        configured: Option<&str>,
        advertised: &[AuthMethod],
    ) -> Option<AuthMethodId> {
        if let Some(method) = configured {
            // `auth_method = "none"`: operator opt-out — skip client-driven
            // `authenticate` entirely. For an agent that is ALREADY authenticated
            // out-of-band (codex with a valid ~/.codex/auth.json), codex-acp's
            // `chat-gpt` authenticate is redundant-but-not-idempotent: when its
            // accountRead/refresh doesn't confirm the login it falls into an
            // INTERACTIVE browser OAuth flow and hangs headless runs until the
            // handshake timeout ("initialize handshake timed out"). This is the
            // softer policy the note below anticipated.
            if method == "none" {
                return None;
            }
            return Some(AuthMethodId::new(method));
        }
        if advertised.is_empty() {
            return None;
        }

        for preferred in Self::CHATGPT_AUTH_IDS {
            if let Some(method) = advertised
                .iter()
                .find(|method| method.id().0.as_ref() == *preferred)
            {
                return Some(method.id().clone());
            }
        }

        advertised.first().map(|method| method.id().clone())
    }

    /// Inject a concrete [`PolicyEngine`] for reverse `session/request_permission`
    /// decisions, replacing the default auto-approve. Swaps the engine the already-
    /// registered permission handler reads (see [`Self::policy`]), so it takes
    /// effect for subsequent requests. Builder-style so call sites stay
    /// `connect(..)?.with_policy(..)`; Task 6's `main` threads its policy through here.
    #[must_use]
    pub fn with_policy(self, policy: Arc<dyn PolicyEngine>) -> Self {
        if let Ok(mut p) = self.policy.lock() {
            *p = policy;
        }
        self
    }

    /// Inject the bridge-owned deferred-permission registry used by the reverse
    /// `session/request_permission` handler.
    #[must_use]
    pub fn with_permission_registry(self, reg: Arc<PermissionRegistry>) -> Self {
        if let Ok(mut r) = self.permission_registry.lock() {
            *r = Some(reg);
        }
        self
    }

    /// Override the deferred-permission timeout. Primarily used by tests; live
    /// config wiring is in the follow-up task.
    #[must_use]
    pub fn with_permission_timeout_ms(self, ms: u64) -> Self {
        self.perm_timeout_ms.store(ms, Ordering::Relaxed);
        self
    }

    /// Decide a reverse `session/request_permission` and map the `PolicyEngine`
    /// verdict onto an ACP [`RequestPermissionOutcome`].
    ///
    /// Mapping (per the Task-5 policy table):
    /// * **Approve** → select the first `AllowOnce` option; fallback the first
    ///   `AllowAlways`; if NEITHER allow option exists (e.g. agent offered only
    ///   reject options), `Cancelled`. We must NOT fall back to the first
    ///   arbitrary option: selecting a reject option under an approve policy
    ///   would be a correctness inversion (permanent deny when intent was grant).
    /// * **Deny** (`Err(PermissionDenied)`) → first `RejectOnce`; fallback first
    ///   `RejectAlways`; fallback `Cancelled` if no reject option exists.
    /// * **Any other policy error** (abstain) → `Cancelled`.
    fn decide_permission(
        policy: &PolicyHandle,
        req: &RequestPermissionRequest,
    ) -> RequestPermissionOutcome {
        // Model the agent's tool-call permission ask as a non-interactive
        // `PermissionRequest` carrying the tool-call id (best-effort request id).
        // The default auto-approver approves it; a real engine may deny/abstain.
        let perm_req = PermissionRequest::with_id(req.tool_call.tool_call_id.0.to_string(), false);
        let decision = policy
            .lock()
            .ok()
            .map(|p| p.decide(&perm_req, &SessionContext));

        match decision {
            Some(verdict) => Self::map_verdict_to_outcome(verdict, &req.options),
            None => RequestPermissionOutcome::Cancelled,
        }
    }

    /// Resolve one reverse `session/request_permission` to an ACP outcome.
    ///
    /// DEAD-SAFE: when the policy returns `Decide`, this preserves the pre-slice
    /// `decide_permission` mapping, including `with_id(..., false)`.
    async fn resolve_permission_outcome(
        policy: &PolicyHandle,
        registry: Option<&Arc<PermissionRegistry>>,
        turn_meta: Option<TurnMeta>,
        cancelled: Option<Arc<AtomicBool>>,
        timeout_ms: u64,
        req: &RequestPermissionRequest,
    ) -> RequestPermissionOutcome {
        let perm_req = PermissionRequest::with_id(req.tool_call.tool_call_id.0.to_string(), false);
        let outcome = policy
            .lock()
            .ok()
            .map(|p| p.interactive_decide(&perm_req, &SessionContext));

        match outcome {
            None => RequestPermissionOutcome::Cancelled,
            Some(PolicyOutcome::Decide(verdict)) => {
                Self::map_verdict_to_outcome(verdict, &req.options)
            }
            Some(PolicyOutcome::Defer) => {
                let (Some(reg), Some(meta)) = (registry, turn_meta) else {
                    return Self::deny_outcome(&req.options);
                };
                if cancelled.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                    return RequestPermissionOutcome::Cancelled;
                }
                let request_id = req.tool_call.tool_call_id.0.to_string();
                let key = PermKey {
                    context_id: meta.context_id,
                    generation: meta.generation,
                    op: meta.op,
                    request_id,
                };
                let view = Self::pending_view(req, &key, timeout_ms);
                let key_for_cancel = key.clone();
                let (rx, _guard) = reg.register(key, view);
                if cancelled.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                    reg.resolve(&key_for_cancel, PermissionResolution::Cancelled);
                }
                let res = tokio::select! {
                    biased;
                    r = rx => r.unwrap_or(PermissionResolution::Cancelled),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => {
                        PermissionResolution::Decided(PermitDecision::Deny {
                            option_id: None,
                            reason: Some("timeout".into()),
                        })
                    }
                };
                match res {
                    PermissionResolution::Decided(d) => {
                        Self::map_permit_to_outcome(d, &req.options)
                    }
                    PermissionResolution::Cancelled => RequestPermissionOutcome::Cancelled,
                }
            }
        }
    }

    fn map_verdict_to_outcome(
        verdict: Result<PermissionDecision, BridgeError>,
        options: &[PermissionOption],
    ) -> RequestPermissionOutcome {
        match verdict {
            Ok(PermissionDecision::Approve) => Self::select_permission_option(
                options,
                &[
                    PermissionOptionKind::AllowOnce,
                    PermissionOptionKind::AllowAlways,
                ],
            )
            .unwrap_or(RequestPermissionOutcome::Cancelled),
            Err(BridgeError::PermissionDenied) => Self::deny_outcome(options),
            _ => RequestPermissionOutcome::Cancelled,
        }
    }

    fn map_permit_to_outcome(
        decision: PermitDecision,
        options: &[PermissionOption],
    ) -> RequestPermissionOutcome {
        match decision {
            PermitDecision::Approve { option_id } => option_id
                .and_then(|id| {
                    Self::select_permission_option_id_kind(
                        options,
                        &id,
                        &[
                            PermissionOptionKind::AllowOnce,
                            PermissionOptionKind::AllowAlways,
                        ],
                    )
                })
                .unwrap_or_else(|| {
                    Self::select_permission_option(
                        options,
                        &[
                            PermissionOptionKind::AllowOnce,
                            PermissionOptionKind::AllowAlways,
                        ],
                    )
                    .unwrap_or(RequestPermissionOutcome::Cancelled)
                }),
            PermitDecision::Deny { option_id, .. } => option_id
                .and_then(|id| {
                    Self::select_permission_option_id_kind(
                        options,
                        &id,
                        &[
                            PermissionOptionKind::RejectOnce,
                            PermissionOptionKind::RejectAlways,
                        ],
                    )
                })
                .unwrap_or_else(|| Self::deny_outcome(options)),
            PermitDecision::Modify { option_id, .. } => {
                Self::select_permission_option_id(options, &option_id)
                    .unwrap_or(RequestPermissionOutcome::Cancelled)
            }
            PermitDecision::Escalate { .. } => Self::deny_outcome(options),
        }
    }

    fn deny_outcome(options: &[PermissionOption]) -> RequestPermissionOutcome {
        Self::select_permission_option(
            options,
            &[
                PermissionOptionKind::RejectOnce,
                PermissionOptionKind::RejectAlways,
            ],
        )
        .unwrap_or(RequestPermissionOutcome::Cancelled)
    }

    fn select_permission_option(
        options: &[PermissionOption],
        kinds: &[PermissionOptionKind],
    ) -> Option<RequestPermissionOutcome> {
        for k in kinds {
            if let Some(opt) = options.iter().find(|o| o.kind == *k) {
                return Some(RequestPermissionOutcome::Selected(
                    SelectedPermissionOutcome::new(opt.option_id.clone()),
                ));
            }
        }
        None
    }

    fn select_permission_option_id(
        options: &[PermissionOption],
        option_id: &str,
    ) -> Option<RequestPermissionOutcome> {
        options
            .iter()
            .find(|o| o.option_id.0.as_ref() == option_id)
            .map(|opt| {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    opt.option_id.clone(),
                ))
            })
    }

    fn select_permission_option_id_kind(
        options: &[PermissionOption],
        option_id: &str,
        kinds: &[PermissionOptionKind],
    ) -> Option<RequestPermissionOutcome> {
        options
            .iter()
            .find(|o| o.option_id.0.as_ref() == option_id && kinds.contains(&o.kind))
            .map(|opt| {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    opt.option_id.clone(),
                ))
            })
    }

    fn pending_view(
        req: &RequestPermissionRequest,
        key: &PermKey,
        timeout_ms: u64,
    ) -> PendingPermissionView {
        PendingPermissionView {
            request_id: key.request_id.clone(),
            tool_call_id: req.tool_call.tool_call_id.0.to_string(),
            generation: key.generation,
            op: key.op.clone(),
            title: Self::cap_permission_text(
                req.tool_call.fields.title.as_deref().unwrap_or_default(),
            ),
            options: req
                .options
                .iter()
                .map(|opt| PermissionOptionView {
                    option_id: opt.option_id.0.to_string(),
                    name: opt.name.clone(),
                    kind: Self::permission_kind_string(opt.kind),
                })
                .collect(),
            raw_input: req
                .tool_call
                .fields
                .raw_input
                .as_ref()
                .and_then(|raw| serde_json::to_string(raw).ok())
                .map(|raw| Self::cap_permission_text(&raw)),
            timeout_ms,
        }
    }

    fn permission_kind_string(kind: PermissionOptionKind) -> String {
        serde_json::to_value(kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("{kind:?}"))
    }

    fn cap_permission_text(s: &str) -> String {
        if s.len() <= PERMISSION_VIEW_CAP {
            return s.to_string();
        }
        let mut end = 0;
        for (idx, _) in s.char_indices() {
            if idx > PERMISSION_VIEW_CAP {
                break;
            }
            end = idx;
        }
        s[..end].to_string()
    }

    /// Negotiated agent capabilities from the most recent `initialize`.
    #[must_use]
    pub fn agent_capabilities(&self) -> Option<&AgentCapabilities> {
        self.conn.as_ref().map(|c| &c.agent_capabilities)
    }

    /// Authentication methods the agent advertised at `initialize`.
    #[must_use]
    pub fn auth_methods(&self) -> Option<&[AuthMethod]> {
        self.conn.as_ref().map(|c| c.auth_methods.as_slice())
    }

    /// Access the SDK connection handle. Returns `Err(AgentCrashed)` if no SDK
    /// connection exists, so prompt routing gets a clean error seam instead of a
    /// panic inside the event loop. Used to send agent-bound requests.
    fn cx(&self) -> Result<&ConnectionTo<Agent>, BridgeError> {
        self.conn.as_ref().map(|c| &c.cx).ok_or_else(|| {
            BridgeError::agent_crashed("SDK connection handle unavailable (backend not connected)")
        })
    }

    /// The per-turn chunk routing registry shared with the notification handler.
    fn updates(&self) -> Result<&UpdateRegistry, BridgeError> {
        self.conn.as_ref().map(|c| &c.updates).ok_or_else(|| {
            BridgeError::agent_crashed(
                "update routing registry unavailable (backend not connected)",
            )
        })
    }

    fn take_pending_turn_meta(&self, session: &SessionId) -> Option<TurnMeta> {
        self.pending_turn_meta
            .lock()
            .expect("pending_turn_meta lock")
            .remove(session)
    }

    fn take_pending_turn_liveness(&self, session: &SessionId) -> Option<TurnLivenessRequestV1> {
        self.pending_turn_liveness
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session)
    }

    fn process_flight_owner(session: &SessionId) -> Option<ResourceFlightOwnerV1> {
        ResourceFlightOwnerV1::new(
            NodeId::parse("acp-session-owner").ok()?,
            session.as_str().to_owned(),
        )
        .ok()
    }

    /// Attach is an admission gate: a session whose owner cannot be durably
    /// registered never becomes active, preserving the escalation owner census.
    fn attach_process_flight_owner(&self, session: &SessionId) -> Result<(), BridgeError> {
        let owner_key_fingerprint = AcpTraceEvent::owner_key_fingerprint(session.as_str());
        let owner = Self::process_flight_owner(session).ok_or_else(|| {
            AcpTraceEvent::ProcessFlightOwnerAttachFailed {
                owner_key_fingerprint,
                supervised_lock_poisoned: false,
            }
            .emit();
            BridgeError::agent_crashed("ACP process-flight owner is invalid")
        })?;
        #[cfg(test)]
        if self.fail_process_owner_attach.load(Ordering::SeqCst) {
            AcpTraceEvent::ProcessFlightOwnerAttachFailed {
                owner_key_fingerprint,
                supervised_lock_poisoned: false,
            }
            .emit();
            return Err(BridgeError::agent_crashed(
                "ACP process-flight owner attachment failed",
            ));
        }
        let supervised = self.supervised.lock().map_err(|_| {
            AcpTraceEvent::ProcessFlightOwnerAttachFailed {
                owner_key_fingerprint,
                supervised_lock_poisoned: true,
            }
            .emit();
            BridgeError::agent_crashed("ACP supervised process lock is poisoned")
        })?;
        // A missing supervisor is refused by the public attachment's load-bearing
        // resource-flight re-read below. Internal session attachment reaches this
        // helper only after spawn has published `supervised`.
        if let Some(supervised) = supervised.as_ref() {
            supervised.attach_owner(owner).map_err(|_| {
                AcpTraceEvent::ProcessFlightOwnerAttachFailed {
                    owner_key_fingerprint,
                    supervised_lock_poisoned: false,
                }
                .emit();
                BridgeError::agent_crashed("ACP process-flight owner attachment failed")
            })?;
        }
        Ok(())
    }

    /// Detach is cleanup, not admission: a failure is returned loudly after the
    /// caller finishes the rest of session cleanup. A successful transition is
    /// already durable as the flight's exact `OwnerDetached` journal row.
    fn detach_process_flight_owner(&self, session: &SessionId) -> Result<(), BridgeError> {
        let owner_key_fingerprint = AcpTraceEvent::owner_key_fingerprint(session.as_str());
        let owner = Self::process_flight_owner(session).ok_or_else(|| {
            AcpTraceEvent::ProcessFlightOwnerDetachFailed {
                owner_key_fingerprint,
                supervised_lock_poisoned: false,
            }
            .emit();
            BridgeError::agent_crashed("ACP process-flight owner is invalid")
        })?;
        #[cfg(test)]
        if self.fail_process_owner_detach.load(Ordering::SeqCst) {
            AcpTraceEvent::ProcessFlightOwnerDetachFailed {
                owner_key_fingerprint,
                supervised_lock_poisoned: false,
            }
            .emit();
            return Err(BridgeError::agent_crashed(
                "ACP process-flight owner detachment failed",
            ));
        }
        let supervised = self.supervised.lock().map_err(|_| {
            AcpTraceEvent::ProcessFlightOwnerDetachFailed {
                owner_key_fingerprint,
                supervised_lock_poisoned: true,
            }
            .emit();
            BridgeError::agent_crashed("ACP supervised process lock is poisoned")
        })?;
        if let Some(supervised) = supervised.as_ref() {
            supervised.detach_owner(&owner).map_err(|_| {
                AcpTraceEvent::ProcessFlightOwnerDetachFailed {
                    owner_key_fingerprint,
                    supervised_lock_poisoned: false,
                }
                .emit();
                BridgeError::agent_crashed("ACP process-flight owner detachment failed")
            })?;
        }
        Ok(())
    }

    /// Look up (or create) the per-bridge-session state for `key`, cloning the
    /// `Arc` out so the map mutex is released before any await. Always returns
    /// the SAME `Arc` for a given key, so the `OnceCell`/turn-lock/latch inside
    /// are shared across all callers for that bridge session.
    ///
    /// The critical section is a HashMap get-or-insert that NEVER yields, so the
    /// async `lock().await` is held only for nanoseconds — there is no deadlock
    /// risk and no chance of holding the map lock across an await. (`try_lock`
    /// would PANIC if two tasks on different runtime threads raced here.)
    async fn session_entry(&self, key: &SessionId) -> Result<Arc<AgentSession>, BridgeError> {
        let mut map = self.sessions.lock().await;
        self.session_entry_in(&mut map, key)
    }

    /// [`Self::session_entry`] for a caller that already holds the session map.
    fn session_entry_in(
        &self,
        map: &mut HashMap<SessionId, Arc<AgentSession>>,
        key: &SessionId,
    ) -> Result<Arc<AgentSession>, BridgeError> {
        if let Some(s) = map.get(key) {
            return Ok(Arc::clone(s));
        }
        // Attach before publication. Failure blocks the turn and leaves no map
        // entry that could later be mistaken for an active, registered owner.
        self.attach_process_flight_owner(key)?;
        let s = Arc::new(AgentSession::new());
        map.insert(key.clone(), Arc::clone(&s));
        Ok(s)
    }

    /// Ensure the agent-minted session for bridge key `key` exists, minting it
    /// LAZILY via `session/new` on first call and reusing the stored id after.
    ///
    /// Exactly-once minting [Cx-M2]: concurrent first calls for the same `key`
    /// serialize on `init_lock`; the winner moves the guard into a spawned task,
    /// so the agent sees `session/new` ONCE and caller cancellation cannot abort it.
    ///
    /// Cancel-latch [Cx-M2]: the minting task — and only it — drains the latch
    /// AFTER `OnceCell` has published the id (so a concurrent `request_cancel`
    /// can already observe it); if a `cancel` raced ahead of creation it fires
    /// `session/cancel` for the freshly-minted id so the cancel is not dropped.
    /// The latch is *claimed* with an atomic swap so exactly one of the minting
    /// task and a concurrent `request_cancel` sends the notification (no double).
    ///
    /// Lost-cancel window closed: the task publishes the `OnceCell` id, then
    /// drains the latch. If `request_cancel` ran while the id was not observable,
    /// it stored `true`; once the id is visible, it and the initializer race on
    /// the same `swap` and exactly one sends.
    ///
    /// `prompt` calls this, then acquires `turn_lock` and sends `session/prompt`.
    ///
    /// The mint acts on `entry`, which the caller resolved `key` to, and never
    /// looks `key` up itself: `key` only names the config stash to read and
    /// where the minted session's catalog is filed. So a caller mints for,
    /// locks and admits a turn on one and the same entry, and if release
    /// unpublished that entry in the meantime the call is refused instead of
    /// being served from a replacement entry that no release would close.
    async fn ensure_session_for(
        &self,
        key: &SessionId,
        entry: &Arc<AgentSession>,
    ) -> Result<AgentSessionId, BridgeError> {
        let snapshot = self.session_config_snapshot(key)?;
        self.ensure_session_observed_with_snapshot(
            key,
            entry,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
            snapshot,
        )
        .await
    }

    /// [`Self::ensure_session_for`] by bridge key, creating the entry if `key`
    /// was never seen. The one lookup happens here.
    #[cfg(test)]
    async fn ensure_session(&self, key: &SessionId) -> Result<AgentSessionId, BridgeError> {
        let entry = self.session_entry(key).await?;
        self.ensure_session_for(key, &entry).await
    }

    async fn ensure_session_observed_with_snapshot(
        &self,
        key: &SessionId,
        entry: &Arc<AgentSession>,
        observer: Arc<dyn DiagnosticObserver>,
        snapshot: SessionConfigSnapshot,
    ) -> Result<AgentSessionId, BridgeError> {
        self.mint_session_observed(key, entry, observer, snapshot, None)
            .await
    }

    /// The mint behind [`Self::ensure_session_observed_with_snapshot`]. With `fork` the agent
    /// session is created by `session/fork` of the source session instead of `session/new`; every
    /// other step (mode/model/effort configuration, rename, publication, cancel-latch drain) is the
    /// same, so a forked session is configured and published exactly like a freshly minted one. A
    /// fork is only ever a first mint: a target that already has an agent session is refused.
    async fn mint_session_observed(
        &self,
        key: &SessionId,
        entry: &Arc<AgentSession>,
        observer: Arc<dyn DiagnosticObserver>,
        snapshot: SessionConfigSnapshot,
        fork: Option<ForkMint>,
    ) -> Result<AgentSessionId, BridgeError> {
        let target_in_use = BridgeError::ForkRefused {
            reason: ForkRefusal::TargetInUse,
        };
        if fork.is_some() && entry.agent_id.get().is_some() {
            return Err(target_in_use);
        }
        let stderr = self
            .stderr_ring
            .as_ref()
            .map(|ring| (ring.clone(), ring.cursor()));
        let lifecycle = AcpLifecycle::new(
            observer,
            self.diagnostic_redactor_for_cwds(std::slice::from_ref(&snapshot.desired_cwd)),
            stderr,
        );
        // One owned snapshot supplies both mint inputs and the lifecycle redactor.
        // A concurrent `configure_session` replacement affects the next snapshot,
        // never half of this attempt.
        let SessionConfigSnapshot {
            desired_cwd,
            config,
            bound_mcp,
        } = snapshot;
        let EffectiveConfig {
            mode,
            model,
            effort,
        } = config;
        let agent_id_for_mint = self
            .config
            .as_ref()
            .map(|c| c.agent_id.clone())
            .unwrap_or_default();

        // A spawned single-flight task owns initialization once it starts. This
        // shields the ACP request and its lifecycle grammar from cancellation of
        // the caller that happened to win the race to initialize.
        let cwd_for_mint = desired_cwd.clone();
        let key_for_mint = key.clone();
        let catalogs_for_mint = Arc::clone(&self.session_catalogs);
        // MCP servers to offer at session/new (ADR-0028). Static per agent (the entry's `mcp`);
        // `{cwd}` is substituted with `cwd_for_mint` inside `new_session_request`. Empty for
        // non-Acp delivery (codex/kiro get MCP via their native channel, not this param).
        let mcp_for_mint: Vec<bridge_core::mcp::McpServerSpec> = bound_mcp
            .clone()
            .or_else(|| self.config.as_ref().map(|config| config.mcp.clone()))
            .unwrap_or_default();
        let mcp_is_bound = bound_mcp.is_some();
        // Record this session's delivered MCP credentials into the shared adapter's process-wide
        // redaction set BEFORE sending session/new or session/fork so no concurrent or subsequent
        // session on the same adapter process can expose them via `resolved_raw_model`.
        self.record_delivered_redaction_values(std::slice::from_ref(&cwd_for_mint), &mcp_for_mint);
        let delivered_redaction_for_mint = Arc::clone(&self.delivered_redaction_values);
        let base_redactor_for_mint = self.config.as_ref().map(|c| c.diagnostic_redactor.clone());
        // The bound on the rename of a newly minted session, when this
        // agent's sessions are renamed at all.
        let rename_bound_for_mint = self
            .config
            .as_ref()
            .filter(|config| config.rename_new_sessions)
            .map(|config| config.rename_timeout);
        let rename_uses_set_title_for_mint = self
            .agent_capabilities()
            .is_some_and(|c| c.session_capabilities.title.is_some());
        let (id, newly_minted) = if let Some(id) = entry.agent_id.get() {
            (id.clone(), false)
        } else {
            let init_guard = Arc::clone(&entry.init_lock).lock_owned().await;
            if entry.is_released() {
                // Release unpublished the entry while this caller queued for
                // it. Whatever was minted for it is being closed, and a mint
                // started now could only be closed in turn.
                return Err(BridgeError::InvalidStateTransition);
            }
            if fork.is_some() && entry.agent_id.get().is_some() {
                return Err(target_in_use);
            }
            if let Some(id) = entry.agent_id.get() {
                drop(init_guard);
                (id.clone(), false)
            } else {
                if let Ok(mut active_cwd) = entry.active_mint_cwd.lock() {
                    *active_cwd = Some(desired_cwd.clone());
                }
                // Own cleanup before the first await after publication. If the
                // caller is cancelled while waiting to install the process
                // redactor, this local guard clears the attempt; once the
                // initializer is spawned, ownership moves into that task.
                let active_mint_cwd = ActiveMintCwdGuard(Arc::clone(entry));
                #[cfg(test)]
                {
                    let hook = self
                        .before_process_redactor_hook
                        .lock()
                        .ok()
                        .and_then(|hook| hook.clone());
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                self.apply_process_redactor_for_live_sessions(None).await;
                let entry_for_init = Arc::clone(entry);
                let cx_for_init = self.cx()?.clone();
                let lifecycle_for_init = lifecycle.clone();
                let stderr_ring_for_init = self.stderr_ring.clone();
                let dispatch_gate_for_init = Arc::clone(&self.dispatch_gate);
                let unavailable_for_init = Arc::clone(&self.unavailable);
                #[cfg(test)]
                let fail_deferred_cancel_send = Arc::clone(&self.fail_deferred_cancel_send);
                let config_budget = self
                    .config
                    .as_ref()
                    .map_or(DEFAULT_FORK_TIMEOUT, |cfg| cfg.fork_timeout);
                let fork_deadline = fork.as_ref().map(|fork| fork.deadline);
                let task = tokio::spawn(async move {
                    let _init_guard = init_guard;
                    let entry = entry_for_init;
                    let cx = cx_for_init;
                    let lifecycle = lifecycle_for_init;
                    let _active_mint_cwd = active_mint_cwd;
                    let mut process_evidence = MintProcessEvidenceGuard::new(stderr_ring_for_init);
                    let setup = async {
                        // (1) session/new — mint the agent session id (or session/fork, which
                        // returns the same shape).
                        lifecycle
                            .record(
                                DiagnosticPhase::SessionCreate,
                                PhaseStatus::Started,
                                None,
                                None,
                                None,
                            )
                            .await?;
                        // From request installation until durable minted-cwd
                        // publication, the process may have consumed a
                        // cwd-expanded credential that a later bounded policy
                        // cannot safely enumerate. Any error/abort in this
                        // interval makes process stderr metadata-only.
                        process_evidence.arm();
                        let sent = match fork {
                            Some(fork) => {
                                let req = Self::fork_session_request(
                                    fork.source_id,
                                    PathBuf::from(&cwd_for_mint),
                                    &mcp_for_mint,
                                    mcp_is_bound,
                                );
                                let sent = cx.send_request(req).block_task().await;
                                // The source's history is copied once the adapter answers; its
                                // next turn, or a sibling fork, may start from here. (The
                                // deadline drops these with the rest of the setup.)
                                drop(fork.source_turn);
                                drop(fork.serial);
                                sent
                            }
                            None => {
                                let req = if mcp_is_bound {
                                    Self::model_aware_new_session_request_from_rendered(
                                        PathBuf::from(&cwd_for_mint),
                                        &mcp_for_mint,
                                    )
                                } else {
                                    Self::model_aware_new_session_request(
                                        PathBuf::from(&cwd_for_mint),
                                        &mcp_for_mint,
                                    )
                                };
                                cx.send_request(req).block_task().await
                            }
                        };
                        let resp = match sent {
                            Ok(resp) => resp,
                            Err(error) => {
                                AcpTraceEvent::SessionCreateFailed.emit();
                                return Err(lifecycle
                                    .failure(
                                        DiagnosticPhase::SessionCreate,
                                        Some(DiagnosticPhase::Authenticate),
                                        DiagnosticFailureClass::Transport,
                                        FailureDisposition::RetrySameTarget,
                                        "acp.session_create.transport",
                                        "ACP session creation failed",
                                        Some(error.to_string()),
                                        false,
                                        None,
                                        None,
                                        None,
                                    )
                                    .await);
                            }
                        };
                        let id = resp.session_id;
                        // The agent-side session exists from here on, whether or
                        // not the configuration below publishes it as `agent_id`.
                        let mut abandoned_mint =
                            AbandonedMintGuard::arm(Arc::clone(&entry), id.clone());
                        let opts0 = resp.config_options.unwrap_or_default();
                        let modes0 = resp.modes;
                        let models0 = resp.models;
                        lifecycle
                            .record(
                                DiagnosticPhase::SessionCreate,
                                PhaseStatus::Completed,
                                None,
                                None,
                                None,
                            )
                            .await?;

                        let mut operation = DiagnosticOperation::Mode;
                        let configure = async {
                            // (2) set_mode — HARD error, configured INSIDE the closure (before
                            // returning the id). The operator asked for a specific mode; if the
                            // agent REJECTS the mode id we FAIL session setup. Because this
                            // `?`-returns from the task before publishing the id, so the
                            // `OnceCell` stays UNINITIALIZED and the next `ensure_session`
                            // re-runs the full mint+configure rather than seeing a committed-but-
                            // unconfigured session and silently proceeding in the WRONG mode.
                            // (No prompt is sent on a failed setup, so the minted-then-abandoned
                            // agent session does no uncontrolled work.)
                            if let Some(mode) = mode.as_deref() {
                                lifecycle
                                    .record(
                                        DiagnosticPhase::ConfigApply,
                                        PhaseStatus::Started,
                                        Some(DiagnosticOperation::Mode),
                                        None,
                                        None,
                                    )
                                    .await?;
                                if let Err(error) = cx
                                    .send_request(Self::set_mode_request(id.clone(), mode))
                                    .block_task()
                                    .await
                                {
                                    return Err(lifecycle
                                        .failure(
                                            DiagnosticPhase::ConfigApply,
                                            Some(DiagnosticPhase::SessionCreate),
                                            DiagnosticFailureClass::Model,
                                            FailureDisposition::Fatal,
                                            "acp.config.mode_rejected",
                                            "ACP mode configuration was rejected",
                                            Some(error.to_string()),
                                            false,
                                            None,
                                            Some(DiagnosticOperation::Mode),
                                            None,
                                        )
                                        .await);
                                }
                                lifecycle
                                    .record(
                                        DiagnosticPhase::ConfigApply,
                                        PhaseStatus::Completed,
                                        Some(DiagnosticOperation::Mode),
                                        None,
                                        None,
                                    )
                                    .await?;
                            }

                            // (3) model remains hard. (4) effort remains best-effort, but is
                            // observed as its own typed operation after model settles.
                            let mut refreshed_surface = ConfigSurface::new(opts0, models0);
                            let fold_model_effort = refreshed_surface.supports_effort_model_ids()
                                && model.is_some()
                                && effort.is_some();
                            let model_phase_effort = if fold_model_effort { effort } else { None };
                            operation = DiagnosticOperation::Model;
                            // Always validate the advertised/current model surface. With no
                            // pin this still rejects a bridge-blocked current model, matching
                            // the pre-observation safety contract.
                            lifecycle
                                .record(
                                    DiagnosticPhase::ConfigApply,
                                    PhaseStatus::Started,
                                    Some(DiagnosticOperation::Model),
                                    None,
                                    None,
                                )
                                .await?;
                            match Self::apply_model_effort(
                                &cx,
                                &id,
                                &agent_id_for_mint,
                                &refreshed_surface,
                                model.as_deref(),
                                model_phase_effort,
                                ApplyPurpose::Mint,
                            )
                            .await
                            {
                                Ok((surface, _)) => refreshed_surface = surface,
                                Err(
                                    ApplyConfigError::NotAdvertised(error)
                                    | ApplyConfigError::Rejected(error),
                                ) => {
                                    return Err(lifecycle
                                        .failure(
                                            DiagnosticPhase::ConfigApply,
                                            Some(DiagnosticPhase::SessionCreate),
                                            DiagnosticFailureClass::Model,
                                            FailureDisposition::Fatal,
                                            "acp.config.model_rejected",
                                            "ACP model configuration failed",
                                            Some(error.to_string()),
                                            false,
                                            None,
                                            Some(DiagnosticOperation::Model),
                                            None,
                                        )
                                        .await);
                                }
                            }
                            lifecycle
                                .record(
                                    DiagnosticPhase::ConfigApply,
                                    PhaseStatus::Completed,
                                    Some(DiagnosticOperation::Model),
                                    model.is_none().then_some("acp.config.model_validated"),
                                    None,
                                )
                                .await?;
                            if effort.is_some() && !fold_model_effort {
                                operation = DiagnosticOperation::Effort;
                                lifecycle
                                    .record(
                                        DiagnosticPhase::ConfigApply,
                                        PhaseStatus::Started,
                                        Some(DiagnosticOperation::Effort),
                                        None,
                                        None,
                                    )
                                    .await?;
                                match Self::apply_model_effort(
                                    &cx,
                                    &id,
                                    &agent_id_for_mint,
                                    &refreshed_surface,
                                    None,
                                    effort,
                                    ApplyPurpose::Mint,
                                )
                                .await
                                {
                                    Ok((surface, _)) => refreshed_surface = surface,
                                    Err(
                                        ApplyConfigError::NotAdvertised(error)
                                        | ApplyConfigError::Rejected(error),
                                    ) => {
                                        return Err(lifecycle
                                            .failure(
                                                DiagnosticPhase::ConfigApply,
                                                Some(DiagnosticPhase::SessionCreate),
                                                DiagnosticFailureClass::Model,
                                                FailureDisposition::Fatal,
                                                "acp.config.effort_rejected",
                                                "ACP effort configuration failed",
                                                Some(error.to_string()),
                                                false,
                                                None,
                                                Some(DiagnosticOperation::Effort),
                                                None,
                                            )
                                            .await);
                                    }
                                }
                                lifecycle
                                    .record(
                                        DiagnosticPhase::ConfigApply,
                                        PhaseStatus::Completed,
                                        Some(DiagnosticOperation::Effort),
                                        Some("acp.config.effort_settled"),
                                        None,
                                    )
                                    .await?;
                            }
                            Ok::<_, BridgeError>(refreshed_surface)
                        };
                        // Forks already share a deadline with session/fork. Fresh mints
                        // get one configuration budget, independent of cold start time.
                        let refreshed_surface = if fork_deadline.is_some() {
                            configure.await?
                        } else {
                            match tokio::time::timeout(config_budget, configure).await {
                                Ok(result) => result?,
                                Err(_) => {
                                    return Err(lifecycle
                                        .failure(
                                            DiagnosticPhase::ConfigApply,
                                            Some(DiagnosticPhase::SessionCreate),
                                            DiagnosticFailureClass::Timeout,
                                            FailureDisposition::RetrySameTarget,
                                            "acp.config.timeout",
                                            "ACP session configuration timed out",
                                            None,
                                            false,
                                            None,
                                            Some(operation),
                                            None,
                                        )
                                        .await)
                                }
                            }
                        };
                        *entry.config_surface.lock().expect("config_surface lock") =
                            Some(refreshed_surface);

                        let stored_surface = entry
                            .config_surface
                            .lock()
                            .expect("config_surface lock")
                            .as_ref()
                            .expect("mint stored its config surface")
                            .clone();
                        let mut session_catalog = caps_from_config_options(&stored_surface.opts);
                        Self::merge_session_models(&mut session_catalog, stored_surface.models);
                        if stored_surface.model_unconfirmed {
                            session_catalog.current_model = None;
                        }
                        Self::merge_session_modes(&mut session_catalog, modes0);
                        if let Some(mode) = mode.as_ref() {
                            session_catalog.current_mode = Some(mode.clone());
                        }

                        // (5) Name the session, for an adapter that is opted in. Last of
                        // the setup, on an id nobody else can see yet, and best effort:
                        // one attempt, and whatever comes of it the mint goes on to
                        // publish this same session. A release that overtakes the mint
                        // here finds the id with `abandoned_mint`, as it would during
                        // any earlier step.
                        if let Some(bound) = rename_bound_for_mint {
                            let plan = match fork_deadline {
                                Some(deadline) => deadline
                                    .checked_sub(FORK_RENAME_PUBLICATION_HEADROOM)
                                    .map(|cutoff| MintRenamePlan {
                                        bound,
                                        fork_cutoff: Some(cutoff),
                                        use_set_title: rename_uses_set_title_for_mint,
                                    }),
                                None => Some(MintRenamePlan {
                                    bound,
                                    fork_cutoff: None,
                                    use_set_title: rename_uses_set_title_for_mint,
                                }),
                            };
                            match plan {
                                Some(plan) => {
                                    Box::pin(Self::rename_minted_session(
                                        &cx,
                                        &dispatch_gate_for_init,
                                        &unavailable_for_init,
                                        id.clone(),
                                        &key_for_mint,
                                        plan,
                                    ))
                                    .await;
                                }
                                None => {
                                    AcpTraceEvent::SessionRenameSkipped {
                                        owner_key_fingerprint: AcpTraceEvent::owner_key_fingerprint(
                                            key_for_mint.as_str(),
                                        ),
                                    }
                                    .emit();
                                }
                            }
                        }

                        // (6) Publish the id, recording with it the cwd that was actually
                        // used to mint this session so the immutability guard below can
                        // compare future requests against what the agent was ACTUALLY given
                        // at session/new (ACP §11A). A release that unpublished the entry
                        // while this mint ran wins: the id stays with `abandoned_mint`,
                        // which hands it over to be closed, and the caller gets the error.
                        entry.publish_minted(id.clone(), cwd_for_mint)?;
                        abandoned_mint.published();
                        let catalog_redactor = Self::build_process_catalog_redactor(
                            base_redactor_for_mint.as_ref(),
                            &delivered_redaction_for_mint,
                        );
                        Self::sanitize_catalog_current_model(
                            &mut session_catalog,
                            &catalog_redactor,
                        );
                        catalogs_for_mint
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(key_for_mint, session_catalog);
                        process_evidence.commit();

                        // Publish the id before draining the cancel latch. A racing
                        // `request_cancel` either claims the same latch or observes
                        // the id and sends; exactly one side handles the raced cancel.
                        if entry.cancel_requested.swap(false, Ordering::SeqCst) {
                            #[cfg(test)]
                            let send_result = if fail_deferred_cancel_send.load(Ordering::SeqCst) {
                                Err(agent_client_protocol::Error::internal_error())
                            } else {
                                cx.send_notification(CancelNotification::new(id.clone()))
                            };
                            #[cfg(not(test))]
                            let send_result =
                                cx.send_notification(CancelNotification::new(id.clone()));
                            if let Err(error) = send_result {
                                return Err(AcpBackend::deferred_cancel_delivery_failure(
                                    &lifecycle,
                                    error.to_string(),
                                )
                                .await);
                            }
                        }

                        Ok::<_, BridgeError>(id)
                    };
                    // A fork's whole setup shares one deadline. On expiry the setup is dropped
                    // where it stands: its guards free the source and the sibling queue, and an
                    // agent session the adapter already returned stays with `abandoned_mint`,
                    // to be closed with the target's release.
                    match fork_deadline {
                        Some(deadline) => match tokio::time::timeout_at(deadline, setup).await {
                            Ok(outcome) => outcome,
                            Err(_) => {
                                AcpTraceEvent::SessionCreateFailed.emit();
                                Err(BridgeError::ForkRefused {
                                    reason: ForkRefusal::Timeout,
                                })
                            }
                        },
                        None => setup.await,
                    }
                });
                let id = task.await.map_err(|_| {
                    BridgeError::agent_crashed("ACP session initialization task failed")
                })??;
                (id, true)
            }
        };

        // Immutability guard (ACP §11A): a session's cwd is fixed at `session/new`.
        // If this call did NOT mint the session (it already existed) but the desired
        // cwd differs from the recorded minted cwd, the caller is trying to reuse a
        // warm session for a DIFFERENT repo — error rather than silently operating in
        // the wrong directory. Matching cwd (same session recycled for the same repo)
        // is fine and does not error.
        if !newly_minted {
            lifecycle
                .record(
                    DiagnosticPhase::SessionCreate,
                    PhaseStatus::Started,
                    None,
                    None,
                    None,
                )
                .await?;
            lifecycle
                .record(
                    DiagnosticPhase::SessionCreate,
                    PhaseStatus::Skipped,
                    None,
                    Some("acp.session.reused"),
                    None,
                )
                .await?;
            lifecycle
                .record(
                    DiagnosticPhase::ConfigApply,
                    PhaseStatus::Started,
                    None,
                    None,
                    None,
                )
                .await?;
            if let Some(minted) = entry.minted_cwd.get() {
                if *minted != desired_cwd {
                    return Err(lifecycle
                        .failure(
                            DiagnosticPhase::ConfigApply,
                            Some(DiagnosticPhase::SessionCreate),
                            DiagnosticFailureClass::Config,
                            FailureDisposition::Fatal,
                            "acp.config.cwd_mismatch",
                            "ACP session cwd cannot change after creation",
                            None,
                            false,
                            None,
                            None,
                            None,
                        )
                        .await);
                }
            }
            lifecycle
                .record(
                    DiagnosticPhase::ConfigApply,
                    PhaseStatus::Skipped,
                    None,
                    Some("acp.config.reused"),
                    None,
                )
                .await?;
        }

        Ok(id)
    }

    /// [`Self::request_cancel_for`] by bridge key, creating the entry if `key`
    /// was never seen.
    #[cfg(test)]
    async fn request_cancel(&self, key: &SessionId) -> Result<CancelDispatch, TeardownFailure> {
        let entry = self
            .session_entry(key)
            .await
            .map_err(|error| TeardownFailure {
                error,
                prompt_may_have_been_accepted: false,
            })?;
        self.request_cancel_for(&entry)
    }

    /// Record a cancel for the bridge session `entry` belongs to, honoring the
    /// create/cancel race.
    ///
    /// * If the agent session already exists, send `session/cancel` for it now.
    /// * If `session/new` is still in flight (or hasn't started), set the latch
    ///   so `ensure_session` flushes the cancel the instant the id is minted.
    /// * If the key was never seen (session ended / never started), it's a no-op
    ///   on the wire but still latches a freshly-created entry defensively.
    ///
    /// Task 4 builds full `cancel()` completion semantics (waiting for the
    /// prompt result with `stopReason:"cancelled"`) on top of this.
    fn request_cancel_for(&self, entry: &AgentSession) -> Result<CancelDispatch, TeardownFailure> {
        let cx = self.cx().map_err(|error| TeardownFailure {
            error,
            prompt_may_have_been_accepted: false,
        })?;
        // Set the latch FIRST so a `session/new` completing concurrently observes
        // it. If the id is ALREADY present, CLAIM the latch (swap→false): if we
        // win the claim we fire now; if the minting task already claimed and
        // fired, we don't double-send.
        entry.cancel_requested.store(true, Ordering::SeqCst);
        if let Some(agent_id) = entry.agent_id.get() {
            if entry.cancel_requested.swap(false, Ordering::SeqCst) {
                Self::send_cancel_under_dispatch_fence(
                    &self.dispatch_gate,
                    &self.unavailable,
                    || Self::turn_prompt_accepted_handle(entry),
                    || {
                        #[cfg(test)]
                        if self.fail_cancel_send.load(Ordering::SeqCst) {
                            return Err(agent_client_protocol::Error::internal_error());
                        }
                        cx.send_notification(CancelNotification::new(agent_id.clone()))
                    },
                )?;
                return Ok(CancelDispatch::Delivered);
            }
        }
        Ok(CancelDispatch::Latched)
    }

    async fn cancel_inner(&self, session: &SessionId) -> Result<CancelDispatch, TeardownFailure> {
        let entry = self
            .session_entry(session)
            .await
            .map_err(|error| TeardownFailure {
                error,
                prompt_may_have_been_accepted: false,
            })?;
        self.cancel_entry(&entry)
    }

    /// [`Self::cancel_inner`] against an entry the caller already holds. It
    /// awaits nothing, so release can run it under its hold of the session map.
    fn cancel_entry(&self, entry: &AgentSession) -> Result<CancelDispatch, TeardownFailure> {
        let dispatch = self.request_cancel_for(entry)?;

        let (turn_active, turn_meta) = if let Some(agent_id) = entry.agent_id.get() {
            self.updates()
                .ok()
                .and_then(|updates| {
                    updates.lock().ok().and_then(|map| {
                        map.get(agent_id).map(|route| {
                            route.cancelled.store(true, Ordering::SeqCst);
                            (Arc::clone(&route.active), route.turn_meta.clone())
                        })
                    })
                })
                .map_or((None, None), |(active, turn_meta)| {
                    (Some(active), turn_meta)
                })
        } else {
            (None, None)
        };
        if let (Some(reg), Some(meta)) = (
            self.permission_registry.lock().ok().and_then(|r| r.clone()),
            turn_meta,
        ) {
            reg.resolve_context_cancelled(&meta.context_id);
        }
        let Some(turn_active) = turn_active else {
            return Ok(dispatch);
        };
        if entry.turn_lock.try_lock().is_ok() {
            return Ok(dispatch);
        }

        let turn_lock = Arc::clone(&entry.turn_lock);
        let supervised = Arc::clone(&self.supervised);
        let container = self.container_reap.clone();
        let reaped = Arc::clone(&self.reaped);
        let unavailable = Arc::clone(&self.unavailable);
        let dispatch_gate = Arc::clone(&self.dispatch_gate);
        let kill_slot = Arc::clone(&entry.turn_kill);
        let grace = self.cancel_grace();
        tokio::spawn(async move {
            if tokio::time::timeout(grace, turn_lock.lock()).await.is_err() {
                if turn_active
                    .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    return;
                }
                // Notification intentionally follows the awaited escalation. Moving it
                // earlier could let the awakened owner tear down the runtime and drop this
                // task before process termination settles, so the reorder is not
                // cancellation-safe.
                AcpBackend::escalate_terminate(
                    &supervised,
                    &container,
                    &reaped,
                    &dispatch_gate,
                    &unavailable,
                )
                .await;
                let kill = kill_slot.lock().ok().and_then(|guard| guard.clone());
                if let Some(kill) = kill {
                    kill.notify_one();
                }
            }
        });
        Ok(dispatch)
    }

    /// Construct from an already-spawned `OwnedProcessTreeV1` child, driving the ACP
    /// connection over its stdin/stdout via the SDK — a thin shim over `connect`
    /// (same validated line transport + tokio→futures-io compat as `spawn`, but for a child
    /// the caller already spawned). The returned backend owns `supervised` for
    /// its lifetime (so `kill_on_drop` does not SIGKILL it on return).
    ///
    /// This replaces the v1 hand-rolled JSON-RPC `from_child`; call sites (the
    /// gated e2es, `main`) now `.await` it.
    pub async fn from_child(
        mut supervised: OwnedProcessTreeV1,
        config: AcpConfig,
    ) -> Result<Self, BridgeError> {
        supervised.apply_stderr_redactor(config.diagnostic_redactor.clone());
        let stderr_ring = supervised.stderr_ring();
        let stderr_cursor = stderr_ring.origin();
        let (stdin, stdout) = {
            let mut child = supervised.child_mut();
            (child.stdin.take(), child.stdout.take())
        };
        let stdin = stdin
            .ok_or_else(|| BridgeError::agent_crashed("agent stdin unavailable in from_child"))?;
        let stdout = stdout
            .ok_or_else(|| BridgeError::agent_crashed("agent stdout unavailable in from_child"))?;
        let transport = validated_acp_transport(stdin.compat_write(), stdout.compat());
        let mut backend = Self::connect_observed_after(
            transport,
            config,
            None,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
            None,
            Some((stderr_ring.clone(), stderr_cursor)),
            None,
        )
        .await?;
        *backend.supervised.lock().expect("supervised lock") = Some(supervised);
        backend.stderr_ring = Some(stderr_ring);
        Ok(backend)
    }

    /// Discovery seam: mint a THROWAWAY `session/new`, read the advertised model/effort/mode
    /// surfaces the agent returns, map them to [`AgentCaps`], and return — **no prompt is sent
    /// and nothing is configured**. This reads the SAME `config_options` the lazy mint
    /// ([`Self::ensure_session_for`]) reads at its step (1), plus the SDK 1.x `modes` state, BEFORE
    /// any model/mode/effort resolution.
    ///
    /// `cwd` is any readable directory: `session/new` requires one (ACP §11A) but discovery reads
    /// nothing from it. The minted session is intentionally NOT registered in `self.sessions` (it
    /// is throwaway), so there is no `forget_session` to call. Teardown is the CALLER's: the host
    /// model-catalog probe ([`crate::catalog_probe`] in the bin) builds a one-shot backend per
    /// agent and drops it, which drives the process flight's V2 final-drop backstop and reaps any
    /// `:ro` container (the [`Drop`] impl). The advertised list is account/adapter-driven and
    /// sandbox-independent, so the probe builds this backend host-side (sandbox stripped).
    pub async fn describe_options(&self, cwd: &std::path::Path) -> Result<AgentCaps, BridgeError> {
        self.describe_options_observed(
            cwd,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
        )
        .await
    }

    pub async fn describe_options_observed(
        &self,
        cwd: &std::path::Path,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<AgentCaps, BridgeError> {
        let cwd_text = cwd.to_string_lossy().into_owned();
        let stderr = self
            .stderr_ring
            .as_ref()
            .map(|ring| (ring.clone(), ring.cursor()));
        let lifecycle = AcpLifecycle::new(
            observer,
            self.diagnostic_redactor_for_cwds(std::slice::from_ref(&cwd_text)),
            stderr,
        );
        lifecycle
            .record(
                DiagnosticPhase::SessionCreate,
                PhaseStatus::Started,
                None,
                None,
                None,
            )
            .await?;
        let cx = match self.cx() {
            Ok(cx) => cx,
            Err(error) => {
                AcpTraceEvent::DiscoverySessionCreateFailed.emit();
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::SessionCreate,
                        Some(DiagnosticPhase::Authenticate),
                        DiagnosticFailureClass::Transport,
                        FailureDisposition::RetrySameTarget,
                        "acp.discovery.session_create.transport",
                        "ACP discovery session creation failed",
                        Some(error.to_string()),
                        false,
                        None,
                        None,
                        None,
                    )
                    .await);
            }
        };
        // session/new with NO MCP servers — discovery configures nothing.
        let req = Self::model_aware_new_session_request(cwd.to_path_buf(), &[]);
        let resp = match cx.send_request(req).block_task().await {
            Ok(resp) => resp,
            Err(error) => {
                AcpTraceEvent::DiscoverySessionCreateFailed.emit();
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::SessionCreate,
                        Some(DiagnosticPhase::Authenticate),
                        DiagnosticFailureClass::Transport,
                        FailureDisposition::RetrySameTarget,
                        "acp.discovery.session_create.transport",
                        "ACP discovery session creation failed",
                        Some(error.to_string()),
                        false,
                        None,
                        None,
                        None,
                    )
                    .await);
            }
        };
        lifecycle
            .record(
                DiagnosticPhase::SessionCreate,
                PhaseStatus::Completed,
                None,
                None,
                None,
            )
            .await?;
        let opts0 = resp.config_options.unwrap_or_default();
        let mut caps = if !opts0.is_empty() {
            caps_from_config_options(&opts0)
        } else {
            AgentCaps::default()
        };
        Self::merge_session_models(&mut caps, resp.models);
        Self::merge_session_modes(&mut caps, resp.modes);
        caps.fork = self.fork_support().is_ok();
        Ok(caps)
    }

    // ── Private helpers ──────────────────────────────────────────────────────

    fn merge_session_modes(caps: &mut AgentCaps, modes: Option<SessionModeState>) {
        let Some(modes) = modes else {
            return;
        };
        caps.current_mode = Some(modes.current_mode_id.0.to_string());
        caps.modes = modes
            .available_modes
            .into_iter()
            .map(|mode| mode.id.0.to_string())
            .collect();
    }

    fn caps_from_model_state(models: &SessionModelState) -> AgentCaps {
        let mut values = models
            .values()
            .into_iter()
            .filter(|model| !is_blocked_model(model))
            .collect::<Vec<_>>();
        values.dedup();
        let current =
            (!is_blocked_model(&models.current_model_id)).then(|| models.current_model_id.clone());
        AgentCaps {
            current_model: current,
            model_configurable: !values.is_empty(),
            models: values,
            ..AgentCaps::default()
        }
    }

    fn merge_session_models(caps: &mut AgentCaps, models: Option<SessionModelState>) {
        let Some(models) = models else {
            return;
        };
        let model_caps = Self::caps_from_model_state(&models);
        caps.current_model = model_caps.current_model;
        caps.models = model_caps.models;
        caps.model_configurable = model_caps.model_configurable;
    }

    /// The configured cancel grace (see [`AcpConfig::cancel_grace`]). Falls back
    /// to the default if no config is set (the `conn: None` test-only path).
    fn cancel_grace(&self) -> std::time::Duration {
        self.config
            .as_ref()
            .map(|c| c.cancel_grace)
            .unwrap_or(DEFAULT_CANCEL_GRACE)
    }

    async fn operation_lifecycle(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> AcpLifecycle {
        let stderr = self
            .stderr_ring
            .as_ref()
            .map(|ring| (ring.clone(), ring.cursor()));
        AcpLifecycle::new(
            observer,
            self.diagnostic_redactor_for_operation(session).await,
            stderr,
        )
    }

    async fn release_session_result(&self, session: &SessionId) -> Result<(), TeardownFailure> {
        // Cleanup is unconditional: even a transport error while sending cancel
        // must not retain stale per-session routing/config state. The error is
        // still returned to the observed owner instead of being discarded.
        let (cancel_result, released) = {
            // One hold of the session map covers marking the entry, cancelling
            // it and removing it, so all three act on the same entry and it is
            // never published while marked. The mark comes before the cancel:
            // a turn admitted ahead of it is already on the wire for the
            // cancel to find, and none is admitted after it (see
            // `AgentSession::admit_turn`). Nor can a mint still running for
            // this entry be published from here on, only closed, while the
            // key is free for a fresh entry once the map is let go.
            let mut sessions = self.sessions.lock().await;
            let cancel_result = self
                .session_entry_in(&mut sessions, session)
                .map_err(|error| TeardownFailure {
                    error,
                    prompt_may_have_been_accepted: false,
                })
                .and_then(|entry| {
                    entry.mark_released();
                    self.cancel_entry(&entry)
                });
            if sessions.contains_key(session) {
                // The agent learns the session is over only from the
                // best-effort `session/close` below, which is sent after
                // bridge ownership is removed, only to an agent that
                // advertises it, and whose acknowledgement does not promise
                // the session's children have already stopped. So the shared
                // process can still emit late text derived from this
                // session's MCP environment, while a future mint will replace
                // the finite exact-value policy. Fail closed before removal so
                // that replacement can retain counts but can never re-enable
                // process stderr text.
                if let Some(stderr_ring) = self.stderr_ring.as_ref() {
                    stderr_ring.retain_metadata_only();
                }
            }
            (cancel_result, sessions.remove(session))
        };
        let owner_detach_result = if released.is_some() {
            // Ordinary release changes owner membership only. Destructive
            // retirement remains a separate, flight-joined adapter action.
            self.detach_process_flight_owner(session)
        } else {
            Ok(())
        };
        self.session_catalogs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session);
        if let Ok(mut configs) = self.session_cfg.lock() {
            configs.remove(session);
        }
        self.pending_turn_meta
            .lock()
            .expect("pending_turn_meta lock")
            .remove(session);
        self.take_pending_turn_liveness(session);
        // Bridge-side state is gone; only now tell the agent. Whichever release
        // removed the entry owns its close, so a repeated or concurrent release
        // of the same key finds nothing left to close. The outcome is traced,
        // never returned: the cancel and owner-detach results below are the
        // whole release contract.
        if let Some(entry) = released {
            self.close_released_agent_sessions(session, entry).await;
        }
        match (cancel_result, owner_detach_result) {
            (Err(failure), _) => Err(failure),
            (Ok(_), Err(error)) => Err(TeardownFailure {
                error,
                prompt_may_have_been_accepted: false,
            }),
            (Ok(_), Ok(())) => Ok(()),
        }
    }

    /// Send ACP `session/close` for every agent-side session that was minted
    /// for a just-released bridge session, so the agent can free that
    /// session's resources while the shared process keeps serving the others.
    ///
    /// Nothing is sent unless the agent advertised the close capability at
    /// initialize and an id was actually minted. The caller's wait is bounded
    /// by one [`AcpConfig::cancel_grace`]: this returns once every close is on
    /// the wire or refused by the fence, or when the grace has passed,
    /// whichever comes first. The closes themselves are not bounded by it. A
    /// close that cannot go out yet stays pending with the flight until the
    /// session's turn lock is free or the adapter is torn down, and the
    /// answers are awaited by the flight alone (see
    /// [`SessionCloser::fly_released`]).
    async fn close_released_agent_sessions(&self, session: &SessionId, entry: Arc<AgentSession>) {
        // One absolute deadline for this caller's wait, and for the flight's
        // wait for a mint, started before any id is collected or sent.
        let deadline = tokio::time::Instant::now() + self.cancel_grace();
        let Some(closer) = self.session_closer(session) else {
            return;
        };
        // Nothing joins the flight: it finishes, and traces, on its own.
        closer.fly_released(entry, deadline).await;
    }

    /// The means of closing `session`'s agent sessions, or `None` when there
    /// is nothing to close them with: the agent did not advertise the close
    /// capability at initialize, or there is no connection.
    fn session_closer(&self, session: &SessionId) -> Option<SessionCloser> {
        if !self.capabilities().close {
            return None;
        }
        Some(SessionCloser {
            cx: self.cx().ok()?.clone(),
            dispatch_gate: Arc::clone(&self.dispatch_gate),
            unavailable: Arc::clone(&self.unavailable),
            grace: self.cancel_grace(),
            owner_key_fingerprint: AcpTraceEvent::owner_key_fingerprint(session.as_str()),
            #[cfg(test)]
            dispatch_delay: None,
            #[cfg(test)]
            sent: Arc::default(),
        })
    }

    /// Last-resort escalation when a cancelled turn does not complete within the
    /// grace window: clone the process capability and join its single retained
    /// SIGTERM→SIGKILL flight for the whole agent process.
    ///
    /// NOTE this NUKES THE ENTIRE AGENT CONNECTION, not just the one turn: this
    /// backend multiplexes all bridge sessions over a single agent process, so
    /// there is no per-turn kill. It is the acceptable last resort for a hung
    /// agent that ignores `session/cancel` — killing it closes the stdio pipes,
    /// which makes every in-flight `send_request` error out, so each driver
    /// surfaces `Err` and releases its turn lock (no caller hangs forever).
    /// A silence or work cutoff therefore fences the connection and defers
    /// the termination while another turn is live on it
    /// ([`Self::fence_with_live_siblings`]).
    ///
    /// On the in-process `connect` test path `supervised` is `None`, so this is a
    /// no-op there (closing the duplex channel is the test's own concern).
    /// The caller awaits this method until the shared flight settles or refuses.
    fn close_connection_fence(dispatch_gate: &Arc<StdMutex<()>>, unavailable: &Arc<AtomicBool>) {
        let _dispatch = dispatch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unavailable.store(true, Ordering::SeqCst);
    }

    /// Close the connection fence, then report whether a turn other than the caller's own is
    /// still live. No prompt is installed once the fence is closed, so a turn counted here
    /// either is already on the wire, and terminating the process would cut it short, or is
    /// about to be refused.
    fn fence_with_live_siblings(
        dispatch_gate: &Arc<StdMutex<()>>,
        unavailable: &Arc<AtomicBool>,
        live_turns: &LiveTurns,
    ) -> bool {
        Self::close_connection_fence(dispatch_gate, unavailable);
        live_turns.count() > 1
    }

    async fn escalate_terminate(
        supervised: &Arc<StdMutex<Option<OwnedProcessTreeV1>>>,
        container: &Option<ReapController>,
        reaped: &Arc<AtomicBool>,
        dispatch_gate: &Arc<StdMutex<()>>,
        unavailable: &Arc<AtomicBool>,
    ) {
        Self::close_connection_fence(dispatch_gate, unavailable);
        let joined = supervised.lock().ok().and_then(|g| g.as_ref().cloned());
        if let Some(child) = joined {
            let termination = child.terminate(TERMINATE_GRACE).await;
            if process_action_failed(&termination) {
                AcpTraceEvent::ProcessFlightEscalationRefused.emit();
            } else {
                AcpTraceEvent::ProcessFlightEscalationSettled.emit();
            }
        }
        // Site B: the agent PROCESS is being nuked → reap its `:ro` container (idempotent; no-op if none).
        AcpBackend::reap_container(container, reaped);
    }

    /// Reap the agent's `:ro` container (idempotent; no-op when `container` is `None`). Called from every
    /// teardown site (spawn-failure, escalate_terminate, retire, Drop) — at most one `docker rm -f` total.
    fn reap_container(container: &Option<ReapController>, reaped: &Arc<AtomicBool>) {
        if let Some(c) = container {
            reaped.store(true, Ordering::SeqCst);
            c.reap_detached();
        }
    }

    /// Map an inbound `session/update` notification (the agent→client streaming
    /// direction) to a modeled [`Update`], or `None` for an unmodeled variant.
    ///
    /// This is the SINGLE inbound-frame mapping seam: the live `on_receive_notification`
    /// handler registered in [`Self::connect`] calls THIS function, and so does the
    /// captured-agent corpus replay test. So a REAL `agent_message_chunk` frame
    /// captured off the wire is parsed (SDK `SessionNotification` deserialization)
    /// and mapped through the exact same code that runs in production — that is what
    /// makes the corpus replay a real conformance proof, not a circular one.
    ///
    /// `agent_message_chunk` with text content is modeled as `Update::Text`, and
    /// `usage_update` is modeled as `Update::Usage`. Every other `SessionUpdate`
    /// variant (thought chunks, plans, tool-call updates, ...) and non-text content
    /// is a tolerant-reader DROP (`None`).
    #[must_use]
    pub fn map_session_update_rich(notif: &SessionNotification) -> Option<OrchEventKind> {
        match &notif.update {
            SessionUpdate::Plan(plan) => Some(OrchEventKind::Plan {
                entries: plan
                    .entries
                    .iter()
                    .take(RICH_VEC_CAP)
                    .map(|entry| BridgePlanEntry {
                        content: Self::cap(&entry.content),
                        priority: Self::plan_entry_priority_str(&entry.priority).to_string(),
                        status: Self::plan_entry_status_str(&entry.status).to_string(),
                    })
                    .collect(),
            }),
            SessionUpdate::ToolCall(tool_call) => Some(OrchEventKind::ToolCall {
                // tool_call_id is agent-controlled + persisted into event_json + the wire frame:
                // cap it at MAP time like every other persisted string (FIX-11).
                tool_call_id: Self::cap(&tool_call.tool_call_id.to_string()),
                title: Self::cap(&tool_call.title),
                kind: Self::tool_kind_str(&tool_call.kind).to_string(),
                status: Self::tool_call_status_str(&tool_call.status).to_string(),
                locations: Self::map_tool_call_locations(&tool_call.locations),
                content: Self::map_tool_call_content(&tool_call.content),
            }),
            SessionUpdate::ToolCallUpdate(update) => Some(OrchEventKind::ToolCallUpdate {
                tool_call_id: Self::cap(&update.tool_call_id.to_string()),
                title: update.fields.title.as_deref().map(Self::cap),
                kind: update
                    .fields
                    .kind
                    .as_ref()
                    .map(|kind| Self::tool_kind_str(kind).to_string()),
                status: update
                    .fields
                    .status
                    .as_ref()
                    .map(|status| Self::tool_call_status_str(status).to_string()),
                locations: update
                    .fields
                    .locations
                    .as_ref()
                    .map(|locations| Self::map_tool_call_locations(locations)),
                content: update
                    .fields
                    .content
                    .as_ref()
                    .map(|content| Self::summarize_tool_call_content(content)),
            }),
            _ => None,
        }
    }

    fn cap(s: &str) -> String {
        if s.len() <= RICH_CONTENT_CAP {
            return s.to_string();
        }

        let mut end = 0;
        for (idx, ch) in s.char_indices() {
            let next = idx + ch.len_utf8();
            if next > RICH_CONTENT_CAP {
                break;
            }
            end = next;
        }
        s[..end].to_string()
    }

    fn map_tool_call_locations(locations: &[ToolCallLocation]) -> Vec<String> {
        locations
            .iter()
            .take(RICH_VEC_CAP)
            .map(|loc| Self::cap(loc.path.to_string_lossy().as_ref()))
            .collect()
    }

    fn map_tool_call_content(content: &[ToolCallContent]) -> Option<ContentSummary> {
        if content.is_empty() {
            None
        } else {
            Some(Self::summarize_tool_call_content(content))
        }
    }

    fn summarize_tool_call_content(content: &[ToolCallContent]) -> ContentSummary {
        let preview = content
            .iter()
            .take(RICH_VEC_CAP)
            .map(Self::tool_call_content_preview)
            .collect::<Vec<_>>()
            .join("\n");
        ContentSummary {
            item_count: content.len(),
            preview: Self::cap(&preview),
        }
    }

    fn tool_call_content_preview(content: &ToolCallContent) -> String {
        match content {
            ToolCallContent::Content(content) => match &content.content {
                ContentBlock::Text(t) => Self::cap(&t.text),
                _ => "[non-text]".to_string(),
            },
            ToolCallContent::Diff(diff) => {
                let added = diff.new_text.lines().count();
                let removed = diff
                    .old_text
                    .as_deref()
                    .map(|old| old.lines().count())
                    .unwrap_or(0);
                Self::cap(&format!(
                    "{} (+{}/-{})",
                    diff.path.to_string_lossy(),
                    added,
                    removed
                ))
            }
            ToolCallContent::Terminal(_) => "[terminal]".to_string(),
            _ => "other".to_string(),
        }
    }

    fn plan_entry_priority_str(priority: &PlanEntryPriority) -> &'static str {
        match priority {
            PlanEntryPriority::High => "high",
            PlanEntryPriority::Medium => "medium",
            PlanEntryPriority::Low => "low",
            _ => "other",
        }
    }

    fn plan_entry_status_str(status: &PlanEntryStatus) -> &'static str {
        match status {
            PlanEntryStatus::Pending => "pending",
            PlanEntryStatus::InProgress => "in_progress",
            PlanEntryStatus::Completed => "completed",
            _ => "other",
        }
    }

    fn tool_kind_str(kind: &ToolKind) -> &'static str {
        match kind {
            ToolKind::Read => "read",
            ToolKind::Edit => "edit",
            ToolKind::Delete => "delete",
            ToolKind::Move => "move",
            ToolKind::Search => "search",
            ToolKind::Execute => "execute",
            ToolKind::Think => "think",
            ToolKind::Fetch => "fetch",
            ToolKind::SwitchMode => "switch_mode",
            ToolKind::Other => "other",
            _ => "other",
        }
    }

    fn tool_call_status_str(status: &ToolCallStatus) -> &'static str {
        match status {
            ToolCallStatus::Pending => "pending",
            ToolCallStatus::InProgress => "in_progress",
            ToolCallStatus::Completed => "completed",
            ToolCallStatus::Failed => "failed",
            _ => "other",
        }
    }

    fn parse_terminal_evidence_notification(
        notif: &SessionNotification,
        binding: &TurnEvidenceBinding,
    ) -> Option<Result<TurnEvidenceEnvelope, EvidenceCompleteness>> {
        let value = serde_json::to_value(notif).ok()?;
        let update = value.get("update")?;
        if update
            .get("sessionUpdate")
            .and_then(serde_json::Value::as_str)
            != Some("agent_message_chunk")
        {
            return None;
        }
        let expected_message_id = format!("{TURN_EVIDENCE_CONTROL_PREFIX}{}", binding.turn_id);
        if update.get("messageId").and_then(serde_json::Value::as_str)
            != Some(expected_message_id.as_str())
        {
            return None;
        }
        let content_text = update
            .get("content")
            .and_then(|content| content.get("text"))
            .and_then(serde_json::Value::as_str);
        let Some(meta) = update.get("_meta").and_then(serde_json::Value::as_object) else {
            return Some(Err(EvidenceCompleteness::Malformed));
        };
        if content_text != Some("") || meta.len() != 1 {
            return Some(Err(EvidenceCompleteness::Malformed));
        }
        let Some(envelope) = meta.get(TURN_EVIDENCE_META_KEY) else {
            return Some(Err(EvidenceCompleteness::Malformed));
        };
        Some(serde_json::from_value(envelope.clone()).map_err(|_| EvidenceCompleteness::Malformed))
    }

    fn thought_delta_len(notif: &SessionNotification) -> Option<usize> {
        let value = serde_json::to_value(notif).ok()?;
        let update = value.get("update")?;
        (update
            .get("sessionUpdate")
            .and_then(serde_json::Value::as_str)
            == Some("agent_thought_chunk"))
        .then(|| {
            update
                .get("content")
                .and_then(|content| content.get("text"))
                .and_then(serde_json::Value::as_str)
                .map(str::len)
        })
        .flatten()
    }

    fn parse_prefix_control_notification(
        notif: &SessionNotification,
        state: &PrefixTurnState,
    ) -> Option<PrefixAttestationStatus> {
        let value = serde_json::to_value(notif).ok()?;
        let update = value.get("update")?;
        if update
            .get("sessionUpdate")
            .and_then(serde_json::Value::as_str)
            != Some("agent_message_chunk")
        {
            return None;
        }
        let message_id = update.get("messageId").and_then(serde_json::Value::as_str);
        let content_text = update
            .get("content")
            .and_then(|content| content.get("text"))
            .and_then(serde_json::Value::as_str);
        let meta = update.get("_meta").and_then(serde_json::Value::as_object);
        let expected_message_id = format!("_b2a_apc_control/{}", state.turn_id);
        let has_reserved_meta =
            meta.is_some_and(|object| object.contains_key(ATTESTED_PREFIX_META_KEY));
        if message_id != Some(expected_message_id.as_str()) {
            return None;
        }
        if !has_reserved_meta {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::MalformedMetadata,
            ));
        }
        if !state.capability.is_supported_v1() {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::BackendCapabilityMismatch,
            ));
        }
        if content_text != Some("") {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::MalformedMetadata,
            ));
        }
        let Some(meta) = meta else {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::MalformedMetadata,
            ));
        };
        if meta.len() != 1 || !meta.contains_key(ATTESTED_PREFIX_META_KEY) {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::MalformedMetadata,
            ));
        }
        let Some(obj) = meta
            .get(ATTESTED_PREFIX_META_KEY)
            .and_then(serde_json::Value::as_object)
        else {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::MalformedMetadata,
            ));
        };
        let Some(kind) = obj.get("kind").and_then(serde_json::Value::as_str) else {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::MalformedMetadata,
            ));
        };
        let expected_fields = match kind {
            "attested" => 8,
            "unavailable" => 6,
            _ => {
                return Some(PrefixAttestationStatus::rejected(
                    state.producer_id.clone(),
                    state.turn_id.clone(),
                    InvalidAttestationReason::MalformedMetadata,
                ));
            }
        };
        if obj.len() != expected_fields {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::MalformedMetadata,
            ));
        }
        if obj
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            != Some(1)
        {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::UnsupportedVersion,
            ));
        }
        if obj.get("issuer_id").and_then(serde_json::Value::as_str)
            != Some(ATTESTED_PREFIX_ISSUER_V1)
        {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::UntrustedIssuer,
            ));
        }
        if obj.get("turn_id").and_then(serde_json::Value::as_str) != Some(state.turn_id.as_str()) {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::TurnMismatch,
            ));
        }
        if obj.get("marker_nonce").and_then(serde_json::Value::as_str)
            != Some(state.marker_nonce_hex.as_str())
        {
            return Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::NonceMismatch,
            ));
        }
        match kind {
            "attested" => {
                let Some(process_prefix_bytes) = obj
                    .get("process_prefix_bytes")
                    .and_then(serde_json::Value::as_str)
                    .and_then(parse_canonical_u64)
                else {
                    return Some(PrefixAttestationStatus::rejected(
                        state.producer_id.clone(),
                        state.turn_id.clone(),
                        InvalidAttestationReason::MalformedMetadata,
                    ));
                };
                let Some(body_len_bytes) = obj
                    .get("body_len_bytes")
                    .and_then(serde_json::Value::as_str)
                    .and_then(parse_canonical_u64)
                else {
                    return Some(PrefixAttestationStatus::rejected(
                        state.producer_id.clone(),
                        state.turn_id.clone(),
                        InvalidAttestationReason::MalformedMetadata,
                    ));
                };
                let Some(body_sha256) = obj
                    .get("body_sha256")
                    .and_then(serde_json::Value::as_str)
                    .and_then(parse_sha256_hex)
                else {
                    return Some(PrefixAttestationStatus::rejected(
                        state.producer_id.clone(),
                        state.turn_id.clone(),
                        InvalidAttestationReason::MalformedMetadata,
                    ));
                };
                Some(PrefixAttestationStatus::AttestedV1(AttestedPrefixV1 {
                    issuer_id: ATTESTED_PREFIX_ISSUER_V1.to_string(),
                    producer_id: state.producer_id.clone(),
                    turn_id: state.turn_id.clone(),
                    body_len_bytes,
                    body_sha256,
                    process_prefix_bytes,
                }))
            }
            "unavailable" => {
                let Some(reason) = obj
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .and_then(no_attestation_reason_from_wire)
                else {
                    return Some(PrefixAttestationStatus::rejected(
                        state.producer_id.clone(),
                        state.turn_id.clone(),
                        InvalidAttestationReason::MalformedMetadata,
                    ));
                };
                Some(PrefixAttestationStatus::unavailable(
                    state.producer_id.clone(),
                    state.turn_id.clone(),
                    reason,
                ))
            }
            _ => Some(PrefixAttestationStatus::rejected(
                state.producer_id.clone(),
                state.turn_id.clone(),
                InvalidAttestationReason::MalformedMetadata,
            )),
        }
    }

    #[must_use]
    pub fn map_session_update(notif: SessionNotification) -> Option<Update> {
        match notif.update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                let final_answer = chunk
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get("codex.phase"))
                    .and_then(serde_json::Value::as_str)
                    == Some("final_answer");
                if let ContentBlock::Text(t) = chunk.content {
                    return Some(if final_answer {
                        Update::FinalAnswer(t.text)
                    } else {
                        Update::Text(t.text)
                    });
                }
                None
            }
            // Slice 2: surface context-window usage. Clock-free (at_ms stamped downstream at record_usage)
            // so the corpus-replay conformance test stays deterministic.
            SessionUpdate::UsageUpdate(u) => {
                Some(Update::Usage(bridge_core::orch::UsageSnapshot {
                    used: Some(u.used),
                    size: Some(u.size),
                    cost: u.cost.map(|c| bridge_core::orch::UsageCost {
                        amount: c.amount,
                        currency: c.currency,
                    }),
                    terminal: None,
                    at_ms: 0,
                }))
            }
            _ => None, // tolerant reader: unmodeled variants / non-text chunk content
        }
    }

    fn map_prompt_response_usage(
        usage: agent_client_protocol::v1::schema::Usage,
    ) -> bridge_core::orch::UsageSnapshot {
        bridge_core::orch::UsageSnapshot {
            used: None,
            size: None,
            cost: None,
            terminal: Some(bridge_core::orch::TerminalUsage {
                total_tokens: usage.total_tokens,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                thought_tokens: usage.thought_tokens,
                cached_read_tokens: usage.cached_read_tokens,
                cached_write_tokens: usage.cached_write_tokens,
            }),
            at_ms: 0,
        }
    }

    /// Map an ACP `StopReason` to the bridge's `Update::Done` stop_reason string.
    /// We use the ACP wire spelling (snake_case) so it matches the protocol and
    /// the existing `Update::Done` stop-reason string convention (e.g.
    /// `end_turn`, `max_tokens`, `cancelled`). The enum is `#[non_exhaustive]`,
    /// so an unknown future variant maps to `"unknown"` rather than failing.
    fn stop_reason_str(stop: StopReason) -> String {
        match stop {
            StopReason::EndTurn => "end_turn",
            StopReason::MaxTokens => "max_tokens",
            StopReason::MaxTurnRequests => "max_turn_requests",
            StopReason::Refusal => "refusal",
            StopReason::Cancelled => STOP_REASON_CANCELLED,
            _ => "unknown",
        }
        .to_string()
    }

    // ── Corpus-replay seams ──────────────────────────────────────────────────
    //
    // These thin wrappers expose the production inbound mapping over the DEFAULT
    // (auto-approve) policy / the wire `stop_reason` mapping, so the captured-agent
    // frame corpus replay test (`tests/corpus_replay.rs`) can feed a REAL frame
    // through the EXACT logic the live connection runs — without standing up a full
    // transport. They add no new behavior; they only re-expose existing code.

    /// Decide a reverse `session/request_permission` under the DEFAULT auto-approve
    /// policy (the deployed 3a policy), for the corpus replay test. Drives the same
    /// [`Self::decide_permission`] the live permission handler calls.
    #[must_use]
    pub fn decide_for_corpus(req: &RequestPermissionRequest) -> RequestPermissionOutcome {
        let policy: PolicyHandle = Arc::new(StdMutex::new(
            Arc::new(AutoApprovePolicy) as Arc<dyn PolicyEngine>
        ));
        Self::decide_permission(&policy, req)
    }

    /// Map a prompt-result [`StopReason`] to the wire `stop_reason` string, for the
    /// corpus replay test. Drives the same [`Self::stop_reason_str`] the prompt
    /// driver uses to build `Update::Done`.
    #[must_use]
    pub fn stop_reason_for_corpus(stop: StopReason) -> String {
        Self::stop_reason_str(stop)
    }
}

// ── AgentBackend impl ────────────────────────────────────────────────────────

impl AcpBackend {
    /// Conformant streaming `session/prompt`.
    ///
    /// 1. `ensure_session` mints/gets the agent session id (lazy, exactly-once).
    /// 2. Register an mpsc `Sender` in the routing registry keyed by the agent
    ///    id BEFORE sending the prompt, so the notification handler can route
    ///    this turn's `agent_message_chunk`s and no chunk races past
    ///    registration.
    /// 3. Spawn a driver task that holds the per-session turn lock for the WHOLE
    ///    streamed turn and `block_task().await`s the `PromptResponse`; the SDK
    ///    delivers chunks meanwhile via the handler → the registered `Sender`.
    /// 4. On the response, the driver unregisters the `Sender` and pushes a
    ///    terminal event, then releases the turn lock (by dropping the guard it
    ///    owns). A completed turn (incl. a real `StopReason::Cancelled`) pushes
    ///    `TurnEvent::Done` → stream yields `Ok(Update::Done{stop_reason, ..})`. A
    ///    `session/prompt` `Err` (agent crash / transport failure) pushes
    ///    `TurnEvent::Failed` → stream yields a terminal `Err` so downstream
    ///    reports the A2A caller `Failed` (NOT a silent `Done{"unknown"}` that
    ///    would read as a clean `Completed`).
    ///
    /// The returned `BackendStream` yields the streamed `Update::Text`s in order,
    /// then exactly one terminal item: `Ok(Update::Done)` on success, or `Err`
    /// on a transport/agent failure.
    async fn prompt_inner(
        &self,
        session: &SessionId,
        parts: Vec<bridge_core::domain::Part>,
        rich_sink: Option<Arc<dyn RichEventSink>>,
        diagnostic_observer: Arc<dyn DiagnosticObserver>,
        activity_recorder: Arc<dyn AttemptRecorder>,
        terminal_evidence: Arc<dyn TerminalEvidenceSink>,
    ) -> Result<BackendStream, BridgeError> {
        let config_snapshot = self.session_config_snapshot(session)?;
        // Adapter identity is frozen at spawn, independently of session model overrides.
        let opencode_adapter = self.opencode_adapter;
        #[cfg(test)]
        {
            let hook = self
                .prompt_snapshot_hook
                .lock()
                .ok()
                .and_then(|hook| hook.clone());
            if let Some(hook) = hook {
                hook();
            }
        }
        let stderr_evidence = self
            .stderr_ring
            .as_ref()
            .map(|ring| (ring.clone(), ring.cursor()));
        let lifecycle = AcpLifecycle::new(
            diagnostic_observer.clone(),
            self.diagnostic_redactor_for_cwds(std::slice::from_ref(&config_snapshot.desired_cwd)),
            stderr_evidence,
        );
        self.require_prompt_connection(&lifecycle).await?;
        let stderr_cursor: Option<ProcessStderrCursor> =
            self.stderr_ring.as_ref().map(ProcessStderrRing::cursor);
        let turn_meta = self.take_pending_turn_meta(session);
        // Taken unconditionally, so a request staged beside a `TurnMeta` never leaks into a
        // later turn; the meta's own request wins.
        let staged_liveness = self.take_pending_turn_liveness(session);
        let producer_id = self
            .config
            .as_ref()
            .map(|config| config.agent_id.clone())
            .unwrap_or_default();
        let prefix_meta = turn_meta.as_ref().map(|meta| {
            prefix_turn_state_for_meta(meta, &producer_id, &self.prefix_attestation_capability)
        });
        let prefix_requested = prefix_meta
            .as_ref()
            .is_some_and(|(requested, _)| *requested);
        let prefix_state = prefix_meta.map(|(_, state)| state);
        terminal_evidence.declare_capability(self.terminal_evidence_capability);
        let evidence_binding = (self.terminal_evidence_capability == EvidenceCapability::V1)
            .then(|| terminal_evidence.binding())
            .flatten();
        let terminal_state = Some(Arc::clone(&terminal_evidence));
        let progress = Arc::new(TurnProgress::new(activity_recorder));
        let _ = progress
            .recorder
            .record(AttemptPhase::Adapter, ActivityReason::PhaseTransition, 1);

        // (1) Mint/get the agent session id. Done OUTSIDE the turn lock so a
        // first-prompt's `session/new` doesn't hold the lock while awaiting.
        // This is the turn's only lookup of `session`: the mint, the turn lock
        // and admission below all act on this one entry, so a release that
        // unpublishes it before the turn is admitted leaves this prompt
        // nothing to mint or start. Resolving the key again could instead mint
        // into a replacement entry that the release never sees and this turn
        // never uses.
        let entry = self.session_entry(session).await?;
        #[cfg(test)]
        {
            let hook = self
                .prompt_entry_hook
                .lock()
                .ok()
                .and_then(|hook| hook.clone());
            if let Some(hook) = hook {
                hook();
            }
        }
        let agent_id = self
            .ensure_session_observed_with_snapshot(
                session,
                &entry,
                diagnostic_observer,
                config_snapshot,
            )
            .await?;

        // Acquire the turn lock as an OWNED guard so it can move into the driver
        // task and be held for the whole streamed turn (released on drop there).
        let turn_guard: OwnedMutexGuard<()> = Arc::clone(&entry.turn_lock).lock_owned().await;
        let provider_effective_model = self.session_catalogs.lock().ok().and_then(|catalogs| {
            catalogs
                .get(session)
                .and_then(|caps| caps.current_model.clone())
        });

        // A caller can pass the first fence check and then queue behind a turn
        // that escalates the shared connection. Revalidate after acquiring the
        // lock so that queued caller cannot dispatch onto a killed/fenced agent.
        self.require_prompt_connection(&lifecycle).await?;
        lifecycle
            .record(
                DiagnosticPhase::PromptStart,
                PhaseStatus::Started,
                None,
                None,
                None,
            )
            .await?;

        // Build the per-turn channel and register its sender BEFORE sending the
        // prompt, so the handler routes every chunk (no drop between send and
        // registration). The driver keeps a clone of the sender to push the
        // terminal Done onto the SAME channel the chunks flow through (so the
        // stream yields chunks then Done, in order).
        let (tx, rx) = mpsc::unbounded_channel::<TurnEvent>();
        let done_sender = tx.clone();
        let (registry, cx, tombstones, live_turns) = match self.conn.as_ref() {
            Some(conn) => (
                Arc::clone(&conn.updates),
                conn.cx.clone(),
                Arc::clone(&conn.terminal_tombstones),
                conn.live_turns.clone(),
            ),
            None => {
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::PromptStart,
                        Some(DiagnosticPhase::ConfigApply),
                        DiagnosticFailureClass::Transport,
                        FailureDisposition::Fatal,
                        "acp.prompt_start.connection_unavailable",
                        "ACP prompt connection was unavailable",
                        None,
                        false,
                        None,
                        None,
                        None,
                    )
                    .await)
            }
        };
        if let Some(meta) = &turn_meta {
            if let PrefixAttestationRequest::CodexCommitMarkerV1 { marker_nonce } =
                &meta.prefix_attestation_request
            {
                if !self.prefix_attestation_capability.is_supported_v1() {
                    // No private method is sent to an incapable backend; with the mode
                    // enabled the terminal status audits the backend's real incapability
                    // reason (backend_declared_incapable / protocol_downgrade).
                } else {
                    let nonce = nonce_hex(marker_nonce);
                    let req = PrefixBeginTurnRequest {
                        schema_version: 1,
                        session_id: agent_id.0.to_string(),
                        turn_id: meta.turn_id.as_str().to_string(),
                        enabled: true,
                        marker_nonce: nonce,
                    };
                    let resp = cx.send_request(req).block_task().await.map_err(|error| {
                        BridgeError::agent_crashed(format!(
                            "attested-prefix beginTurn request failed: {error}"
                        ))
                    })?;
                    if resp.schema_version != 1
                        || !resp.accepted
                        || resp.turn_id != meta.turn_id.as_str()
                    {
                        return Err(BridgeError::agent_crashed(
                            "attested-prefix beginTurn acknowledgement mismatch",
                        ));
                    }
                }
            }
        }

        // Every turn is bounded: the request's values, then the agent's `[agents.liveness]`, then
        // the built-in defaults. A turn staged without metadata or a liveness request takes the
        // defaults.
        let liveness_request = turn_meta
            .as_ref()
            .map(|meta| meta.liveness.clone())
            .or(staged_liveness)
            .unwrap_or_default();
        let watch = Arc::new(TurnWatch::new(resolve_turn_liveness_v1(
            &liveness_request,
            self.config.as_ref().and_then(|c| c.liveness.as_ref()),
        )));
        let board_turn_id = turn_meta
            .as_ref()
            .map(|meta| meta.turn_id.as_str().to_owned())
            .unwrap_or_else(|| agent_id.0.to_string());
        if registry.is_poisoned() {
            return Err(lifecycle
                .failure(
                    DiagnosticPhase::PromptStart,
                    Some(DiagnosticPhase::ConfigApply),
                    DiagnosticFailureClass::Unknown,
                    FailureDisposition::Fatal,
                    "acp.prompt_start.registry_poisoned",
                    "ACP prompt routing lock was unavailable",
                    None,
                    false,
                    None,
                    None,
                    None,
                )
                .await);
        }
        let turn_active = Arc::new(AtomicBool::new(true));
        let prompt_accepted = Arc::new(AtomicBool::new(false));
        let turn_acceptance = TurnAcceptanceGuard::install(
            Arc::clone(&entry.turn_accepted),
            Arc::clone(&prompt_accepted),
        );
        let route = TurnRoute {
            tx,
            watch: Arc::clone(&watch),
            turn_meta,
            cancelled: Arc::new(AtomicBool::new(false)),
            active: Arc::clone(&turn_active),
            prefix_attestation: prefix_state.clone(),
            activity: Arc::clone(&progress),
            terminal_evidence: terminal_state.clone(),
        };
        // Counted before admission, so a liveness escalation that fences the connection sees
        // this turn unless its prompt can no longer be installed (see `LiveTurns`).
        let live_turn = live_turns.enter();
        let req = EvidenceAwarePromptRequest::new(
            Self::prompt_request(agent_id.clone(), &parts),
            evidence_binding,
        );
        let kill = Arc::new(tokio::sync::Notify::new());

        // Admission. This entry and its agent session were selected before the
        // turn lock was taken, and release can have begun for them at any
        // await since. So the route, the kill switch and the request go in
        // together under the entry's ledger lock, which release takes to mark
        // the entry before it cancels: either this turn is on the wire for
        // that cancel to find, or none of it happens and no turn starts on a
        // session that is being closed.
        let admitted = entry.admit_turn(|| {
            registry
                .lock()
                .expect("update routing registry lock")
                .insert(agent_id.clone(), route);

            // Install a FRESH per-turn kill switch on the session: the external cancel
            // grace-watcher fires it to unblock a hung driver (see `cancel`). The
            // driver `select!`s on it and clears the slot on exit.
            *entry.turn_kill.lock().expect("turn_kill lock") = Some(Arc::clone(&kill));

            // This is the accepted-work barrier. The connection-wide gate makes
            // the final availability sample and SDK request installation one
            // atomic ordering point with escalation and retirement. All observer
            // awaits are complete before this short synchronous critical section.
            Self::install_prompt_request(
                &self.dispatch_gate,
                &self.unavailable,
                &prompt_accepted,
                || cx.send_request(req).block_task(),
            )
        });
        let Some(prompt_fut) = admitted else {
            // Release won. Nothing was installed, and the key now mints afresh.
            drop(live_turn);
            return Err(lifecycle
                .failure(
                    DiagnosticPhase::PromptStart,
                    Some(DiagnosticPhase::ConfigApply),
                    DiagnosticFailureClass::Canceled,
                    FailureDisposition::Fatal,
                    "acp.prompt_start.session_released",
                    "ACP session was released before prompt dispatch",
                    None,
                    false,
                    None,
                    None,
                    None,
                )
                .await);
        };
        let Some(prompt_fut) = prompt_fut else {
            turn_active.store(false, Ordering::SeqCst);
            if let Ok(mut map) = registry.lock() {
                map.remove(&agent_id);
            }
            if let Ok(mut slot) = entry.turn_kill.lock() {
                *slot = None;
            }
            drop(live_turn);
            return Err(lifecycle
                .failure(
                    DiagnosticPhase::PromptStart,
                    Some(DiagnosticPhase::ConfigApply),
                    DiagnosticFailureClass::AgentProcess,
                    FailureDisposition::Fatal,
                    "acp.prompt_start.connection_terminated",
                    "ACP connection terminated before prompt dispatch",
                    None,
                    false,
                    None,
                    None,
                    None,
                )
                .await);
        };
        // The prompt is on the wire: a heartbeat can see this turn until its driver ends it.
        // The driver drops the registration before it publishes the turn's terminal, and a
        // dropped driver drops it with everything else it owns.
        let board_registration = self
            .config
            .as_ref()
            .and_then(|config| config.liveness_board.as_ref())
            .zip(liveness_request.observer_key.clone())
            .map(|(board, observer_key)| {
                board.register(
                    observer_key,
                    board_turn_id,
                    Arc::new(TurnBoardProbe {
                        watch: Arc::clone(&watch),
                        agent: producer_id.clone(),
                    }),
                )
            });

        // (3) Driver: holds the turn lock for the whole streamed turn (it OWNS
        // `turn_guard`, releasing the lock only when it finishes) and awaits the
        // `PromptResponse`; the SDK delivers chunks meanwhile via the handler.
        let registry_for_driver = Arc::clone(&registry);
        let tombstones_for_driver = Arc::clone(&tombstones);
        let agent_id_for_driver = agent_id.clone();
        let supervised_for_driver = Arc::clone(&self.supervised);
        let container_for_driver = self.container_reap.clone();
        let reaped_for_driver = Arc::clone(&self.reaped);
        let unavailable_for_driver = Arc::clone(&self.unavailable);
        let dispatch_gate_for_driver = Arc::clone(&self.dispatch_gate);
        let stderr_ring_for_driver = self.stderr_ring.clone();
        let child_output_sampler_done_tx =
            stderr_ring_for_driver
                .as_ref()
                .zip(stderr_cursor)
                .map(|(ring, cursor)| {
                    spawn_owned_child_output_sampler(Arc::clone(&progress), ring.clone(), cursor)
                });
        let kill_slot = Arc::clone(&entry.turn_kill);
        let turn_acceptance_for_driver = turn_acceptance;
        let grace = self.cancel_grace();
        let resolved_liveness = watch.resolved();
        let (liveness_fired_tx, liveness_fired) = oneshot::channel::<TurnLivenessCauseV1>();
        let (liveness_done_tx, liveness_done_rx) = oneshot::channel::<()>();
        spawn_turn_liveness_timer(
            Arc::clone(&watch),
            self.config.as_ref().and_then(|c| c.watchdog.clone()),
            liveness_fired_tx,
            liveness_done_rx,
        );
        tokio::spawn(async move {
            // Hold the turn lock for the entire turn.
            let _turn = turn_guard;
            // Clear operation-scoped acceptance evidence before `_turn` drops,
            // including task abort/unwind paths. The routing entry can be
            // removed earlier once the SDK result is terminal.
            let _turn_acceptance = turn_acceptance_for_driver;

            // Await the prompt result, but bail out on either:
            //   * the CONSUMER dropping the stream (`done_sender.closed()` resolves
            //     when the paired `rx`, moved into the returned `BackendStream`, is
            //     dropped — the A2A caller disconnected mid-turn); we must then
            //     cancel the agent turn rather than leave it running holding the
            //     turn lock; or
            //   * the external cancel grace-watcher firing the kill switch (a hung
            //     agent that ignored `session/cancel` past grace) — we abandon the
            //     await so the lock releases and the caller's stream ends.
            // The accepted-work barrier was crossed under the connection-wide
            // dispatch gate immediately before this task was spawned. Every
            // exit below is therefore post-barrier and fatal.
            tokio::pin!(prompt_fut);
            // Owned and boxed, so that it can outlive the turn (`spawn_detached_start_records`).
            let mut persistence: PendingStartRecords = Box::pin({
                let lifecycle = lifecycle.clone();
                async move {
                    lifecycle
                        .record(
                            DiagnosticPhase::PromptStart,
                            PhaseStatus::Completed,
                            None,
                            None,
                            None,
                        )
                        .await?;
                    lifecycle
                        .record(
                            DiagnosticPhase::PromptStream,
                            PhaseStatus::Started,
                            None,
                            None,
                            None,
                        )
                        .await
                }
            });
            let liveness = async {
                match liveness_fired.await {
                    Ok(cause) => cause,
                    // The timer only drops its sender after the driver is past both selects.
                    Err(_) => std::future::pending::<TurnLivenessCauseV1>().await,
                }
            };
            tokio::pin!(liveness);
            // Recording the start of the stream can wait on a durable observer, so a liveness
            // bound, the kill switch or the consumer leaving also ends that wait, and the turn
            // takes the path that signal owns below. The pending records are kept, not
            // dropped, and finished before the terminal transition: by the driver for a bounded
            // wait, then by a detached flight.
            let (persistence_error, interrupt) = tokio::select! {
                biased;
                persisted = &mut persistence => (persisted.err(), None),
                cause = &mut liveness => (None, Some(PromptDriverInterrupt::Liveness(cause))),
                _ = kill.notified() => (None, Some(PromptDriverInterrupt::KillSwitch)),
                _ = done_sender.closed() => (None, Some(PromptDriverInterrupt::ConsumerClosed)),
            };
            if let Some(error) = persistence_error {
                // Work crossed the accepted-work barrier before persistence
                // failed. Keep the route and turn lock until the request is
                // terminal, or until bounded cancellation escalates the whole
                // shared connection. Returning immediately would let a second
                // prompt overlap an agent that ignored this best-effort cancel.
                let _ = cx.send_notification(CancelNotification::new(agent_id_for_driver.clone()));
                tokio::select! {
                    _ = &mut prompt_fut => {}
                    _ = kill.notified() => {
                        AcpBackend::close_connection_fence(
                            &dispatch_gate_for_driver,
                            &unavailable_for_driver,
                        );
                    }
                    _ = tokio::time::sleep(grace) => {
                        AcpBackend::escalate_terminate(
                            &supervised_for_driver,
                            &container_for_driver,
                            &reaped_for_driver,
                            &dispatch_gate_for_driver,
                            &unavailable_for_driver,
                        )
                        .await;
                    }
                }
                turn_active.store(false, Ordering::SeqCst);
                if let Ok(mut map) = registry_for_driver.lock() {
                    map.remove(&agent_id_for_driver);
                }
                if let Ok(mut slot) = kill_slot.lock() {
                    *slot = None;
                }
                drop(liveness_done_tx);
                drop(child_output_sampler_done_tx);
                drop(board_registration);
                let _ = done_sender.send(TurnEvent::Failed(error));
                return;
            }
            // Set when a silence or work cutoff fenced the connection but left terminating
            // the shared process to this driver, once no other turn is live on it.
            let mut escalation_deferred = false;
            let outcome: Result<_, PromptDriverFailure> = tokio::select! {
                // BIASED: poll the arms in order so a `prompt_fut` that became ready in the SAME
                // poll as a fired liveness bound ALWAYS wins (the natural completion is never
                // relabeled a timeout). Without `biased`, tokio picks a ready arm at random.
                biased;
                outcome = &mut prompt_fut => outcome.map_err(PromptDriverFailure::Sdk),
                _ = async {
                    if interrupt != Some(PromptDriverInterrupt::KillSwitch) {
                        kill.notified().await;
                    }
                } => Err(PromptDriverFailure::KillSwitch),
                fired = async {
                    match interrupt {
                        Some(PromptDriverInterrupt::Liveness(cause)) => cause,
                        _ => (&mut liveness).await,
                    }
                } => {
                    let _ = cx.send_notification(CancelNotification::new(
                        agent_id_for_driver.clone(),
                    ));
                    let cause = match settle_prompt_after_cancel(
                        prompt_fut.as_mut(),
                        kill.as_ref(),
                        grace,
                    )
                    .await
                    {
                        CancelSettle::Prompt(outcome) => {
                            outcome.err().map(|error| error.to_string())
                        }
                        CancelSettle::KillSwitch => None,
                        // The agent ignored the cancel. Terminating the shared process would
                        // also end every other session's turn on it, so a silence or work
                        // cutoff only fences the connection while another turn is live, and
                        // terminates the process once the last one ends (below). The legacy
                        // watchdog escalates at once, as it always has.
                        CancelSettle::GraceElapsed => {
                            if fired != TurnLivenessCauseV1::LegacyWatchdog
                                && AcpBackend::fence_with_live_siblings(
                                    &dispatch_gate_for_driver,
                                    &unavailable_for_driver,
                                    &live_turns,
                                )
                            {
                                escalation_deferred = true;
                            } else {
                                AcpBackend::escalate_terminate(
                                    &supervised_for_driver,
                                    &container_for_driver,
                                    &reaped_for_driver,
                                    &dispatch_gate_for_driver,
                                    &unavailable_for_driver,
                                )
                                .await;
                            }
                            None
                        }
                    };
                    Err(match fired {
                        TurnLivenessCauseV1::LegacyWatchdog => PromptDriverFailure::Watchdog(cause),
                        TurnLivenessCauseV1::WorkCutoff => PromptDriverFailure::WorkCutoff {
                            work_cutoff_ms: resolved_liveness.work_cutoff_ms.unwrap_or_default(),
                            cause,
                        },
                        TurnLivenessCauseV1::Silence => PromptDriverFailure::SilenceCutoff {
                            silence_ms: resolved_liveness.silence_ms.unwrap_or_default(),
                            cause,
                        },
                    })
                },
                _ = done_sender.closed() => {
                    // Early stream-drop → cancel THIS turn's agent session, then
                    // CONTINUE awaiting the prompt result so the turn lock still
                    // releases when the agent finishes/errors. A hung agent that
                    // never returns after the cancel is bounded by a grace timer:
                    // on elapse we nuke the process (closing the pipes) AND treat
                    // the turn as failed so the stream ends even on the in-process
                    // transport (which has no process to kill).
                    let _ = cx.send_notification(CancelNotification::new(
                        agent_id_for_driver.clone(),
                    ));
                    match settle_prompt_after_cancel(
                        prompt_fut.as_mut(),
                        kill.as_ref(),
                        grace,
                    )
                    .await
                    {
                        CancelSettle::Prompt(outcome) => outcome
                            .map_err(PromptDriverFailure::Sdk),
                        CancelSettle::KillSwitch => Err(PromptDriverFailure::KillSwitch),
                        CancelSettle::GraceElapsed => {
                            AcpBackend::escalate_terminate(
                                &supervised_for_driver,
                                &container_for_driver,
                                &reaped_for_driver,
                                &dispatch_gate_for_driver,
                                &unavailable_for_driver,
                            )
                            .await;
                            Err(PromptDriverFailure::DroppedStreamTimeout)
                        }
                    }
                }
            };

            // Unregister this turn's sender FIRST so no late chunk is routed
            // after the terminal Done is emitted.
            turn_active.store(false, Ordering::SeqCst);
            if let Ok(mut map) = registry_for_driver.lock() {
                map.remove(&agent_id_for_driver);
            }
            // Route removal is the control-frame drain barrier: `record_control`
            // runs only under the registry lock while the route is live, and the
            // dispatch loop is serial+FIFO, so every §4.4-conforming control
            // frame (on the wire before the prompt response) was recorded before
            // the response could resolve `prompt_fut`. Closing here makes the
            // terminal classification below causal — a missing-control
            // BackendProtocolViolation is claimed only once no valid in-flight
            // frame can still arrive.
            if let Some(state) = prefix_state.as_ref() {
                state.close_control();
            }
            if let Some(state) = terminal_state.as_ref() {
                state.close();
                if let Some(binding) = state.binding() {
                    if let Ok(mut tombstones) = tombstones_for_driver.lock() {
                        let _ = install_terminal_tombstone(
                            &mut tombstones,
                            agent_id_for_driver.clone(),
                            binding,
                            Arc::clone(state),
                        );
                    }
                }
            }
            let _ =
                progress
                    .recorder
                    .record(AttemptPhase::Adapter, ActivityReason::PhaseTransition, 2);
            drop(liveness_done_tx);
            drop(child_output_sampler_done_tx);
            // The turn is over: it leaves the heartbeat board before its terminal is published.
            drop(board_registration);
            // Clear the kill switch slot now the turn is ending (next turn installs
            // its own); avoids a stale notify firing across turns.
            if let Ok(mut slot) = kill_slot.lock() {
                *slot = None;
            }
            let observed_child_liveness = owned_child_liveness(&supervised_for_driver);
            if let Some(state) = terminal_state.as_ref() {
                state.record_child_liveness(observed_child_liveness);
            }
            let child_advance = match observed_child_liveness {
                bridge_core::terminal_evidence::AcpChildLiveness::Live => Some(1),
                bridge_core::terminal_evidence::AcpChildLiveness::Exited => Some(2),
                bridge_core::terminal_evidence::AcpChildLiveness::Unknown => None,
            };
            if let Some(advance) = child_advance {
                let _ = progress.recorder.record(
                    AttemptPhase::Adapter,
                    ActivityReason::OwnedChildTransition,
                    advance,
                );
            }
            // The turn stops counting as live only now: a deferred escalation must not
            // terminate the process before this driver has observed it.
            drop(live_turn);
            // A turn that ended while the start of its stream was still being recorded
            // finishes those records now, before its terminal transition. Their failure is
            // the turn's terminal, as when they fail first. The wait is bounded, so a stalled
            // observer cannot hold the turn's terminal or its turn lock: past it, the turn
            // fails without them, and a detached flight owns them and records the turn's
            // terminal transition after them.
            let (persistence_error, pending_start_records) = match interrupt {
                Some(_) => {
                    let waited =
                        tokio::time::timeout(PENDING_START_RECORDS_WAIT, persistence.as_mut())
                            .await;
                    match waited {
                        Ok(persisted) => (persisted.err(), None),
                        Err(_) => {
                            AcpTraceEvent::PromptStartRecordsDetached.emit();
                            (None, Some(persistence))
                        }
                    }
                }
                None => (None, None),
            };
            // Records still pending only reach the failure arm below, which hands them on.
            let event = match (persistence_error, outcome) {
                (Some(error), _) => TurnEvent::Failed(error),
                // Turn COMPLETED (incl. a real StopReason::Cancelled, which maps
                // to Done{"cancelled"} — NOT an error). Emit the mapped Done.
                (None, Ok(resp)) if pending_start_records.is_none() => {
                    let _ = progress.recorder.record(
                        AttemptPhase::Adapter,
                        ActivityReason::ProducerTerminal,
                        1,
                    );
                    let stop_reason = AcpBackend::stop_reason_str(resp.prompt.stop_reason);
                    if let Err(error) = lifecycle
                        .record(
                            DiagnosticPhase::PromptStream,
                            PhaseStatus::Completed,
                            None,
                            None,
                            None,
                        )
                        .await
                    {
                        TurnEvent::Failed(error)
                    } else if let Err(error) = lifecycle
                        .record(
                            DiagnosticPhase::PromptFinish,
                            PhaseStatus::Started,
                            None,
                            None,
                            None,
                        )
                        .await
                    {
                        TurnEvent::Failed(error)
                    } else {
                        if let Some(usage) = resp.usage {
                            let _ = done_sender.send(TurnEvent::Usage(
                                AcpBackend::map_prompt_response_usage(usage),
                            ));
                        }
                        match lifecycle
                            .record(
                                DiagnosticPhase::PromptFinish,
                                PhaseStatus::Completed,
                                None,
                                None,
                                None,
                            )
                            .await
                        {
                            Ok(()) => {
                                let prefix_attestation = match prefix_state.as_ref() {
                                    Some(state) => {
                                        state
                                            .terminal_status_after_control_quiescence(
                                                prefix_requested,
                                            )
                                            .await
                                    }
                                    None => PrefixAttestationStatus::default(),
                                };
                                TurnEvent::Done(Update::done_with_attestation(
                                    stop_reason,
                                    prefix_attestation,
                                ))
                            }
                            Err(error) => TurnEvent::Failed(error),
                        }
                    }
                }
                // A transport/agent error (agent crash / mid-turn transport
                // failure), OR a kill-switch/grace escalation, FAILED the turn:
                // surface a terminal Err on the stream so downstream reports the
                // inbound A2A caller `Failed` — never a silent Done{"unknown"}
                // that reads as a clean `Completed`. A turn the agent completed
                // whose start is still not recorded fails too: its completion
                // cannot be recorded before its start, as when those records fail.
                (None, outcome) => {
                    let failure = outcome
                        .err()
                        .unwrap_or(PromptDriverFailure::StartRecordsPending);
                    AcpTraceEvent::PromptFailed.emit();
                    let stderr = stderr_ring_for_driver.as_ref().and_then(|ring| {
                        stderr_cursor.map(|cursor| lifecycle.stderr_snapshot_since(ring, cursor))
                    });
                    if let (Some(ring), Some(cursor)) =
                        (stderr_ring_for_driver.as_ref(), stderr_cursor)
                    {
                        let mut observed_line_count = 0;
                        record_owned_child_output(
                            &progress,
                            ring,
                            cursor,
                            &mut observed_line_count,
                        );
                    }
                    let (class, code, summary, causes, retry_after_ms, reset_at_ms) = match failure
                    {
                        PromptDriverFailure::Sdk(error) => {
                            let evidence = classify_prompt_provider_error(
                                opencode_adapter,
                                provider_effective_model.as_deref(),
                                &error,
                            );
                            let ProviderEvidence {
                                class,
                                code,
                                retry_after_ms,
                                reset_at_ms,
                            } = evidence;
                            (
                                class,
                                code,
                                "ACP prompt failed",
                                vec![error.message],
                                retry_after_ms,
                                reset_at_ms,
                            )
                        }
                        PromptDriverFailure::KillSwitch => (
                            DiagnosticFailureClass::AgentProcess,
                            "acp.prompt.kill_switch",
                            "ACP prompt was terminated after cancellation grace",
                            Vec::new(),
                            None,
                            None,
                        ),
                        PromptDriverFailure::Watchdog(cause) => (
                            DiagnosticFailureClass::Timeout,
                            "acp.prompt.watchdog_timeout",
                            "ACP prompt exceeded its watchdog bound",
                            cause.into_iter().collect(),
                            None,
                            None,
                        ),
                        PromptDriverFailure::SilenceCutoff { silence_ms, cause } => (
                            DiagnosticFailureClass::Timeout,
                            "acp.prompt.silence_cutoff",
                            "ACP prompt exceeded its silence cutoff",
                            std::iter::once(format!(
                                "ACP prompt had no activity for {}s with no tool call or \
                                 permission open",
                                silence_ms / 1_000
                            ))
                            .chain(cause)
                            .collect(),
                            None,
                            None,
                        ),
                        PromptDriverFailure::WorkCutoff {
                            work_cutoff_ms,
                            cause,
                        } => (
                            DiagnosticFailureClass::Timeout,
                            "acp.prompt.work_cutoff",
                            "ACP prompt exceeded its turn work cutoff",
                            std::iter::once(format!(
                                "ACP prompt ran for {}s, its turn work cutoff",
                                work_cutoff_ms / 1_000
                            ))
                            .chain(cause)
                            .collect(),
                            None,
                            None,
                        ),
                        PromptDriverFailure::DroppedStreamTimeout => (
                            DiagnosticFailureClass::Timeout,
                            "acp.prompt.dropped_stream_timeout",
                            "ACP prompt did not stop after its consumer disconnected",
                            Vec::new(),
                            None,
                            None,
                        ),
                        PromptDriverFailure::StartRecordsPending => (
                            DiagnosticFailureClass::Persistence,
                            "acp.prompt.start_records_pending",
                            "ACP prompt finished before the start of its stream was recorded",
                            vec![format!(
                                "the start of the stream was still being recorded {}s after \
                                 the turn ended",
                                PENDING_START_RECORDS_WAIT.as_secs()
                            )],
                            None,
                            None,
                        ),
                    };
                    TurnEvent::Failed(
                        lifecycle
                            .failure_with_retry_metadata(
                                DiagnosticPhase::PromptStream,
                                Some(DiagnosticPhase::PromptStart),
                                class,
                                FailureDisposition::Fatal,
                                code,
                                summary,
                                causes,
                                retry_after_ms,
                                reset_at_ms,
                                true,
                                stderr,
                                None,
                                None,
                                pending_start_records,
                            )
                            .await,
                    )
                }
            };
            // If the consumer already dropped the stream this `send` is a no-op,
            // but the lock-release below is what matters there.
            let _ = done_sender.send(event);
            if escalation_deferred {
                // This turn is over and the fenced connection admits no new prompt, but
                // other turns still run on the shared process. Release this turn, then
                // terminate the process once the last of them has ended.
                drop(_turn_acceptance);
                drop(_turn);
                live_turns.drained().await;
                AcpBackend::escalate_terminate(
                    &supervised_for_driver,
                    &container_for_driver,
                    &reaped_for_driver,
                    &dispatch_gate_for_driver,
                    &unavailable_for_driver,
                )
                .await;
            }
            // `_turn` (the OwnedMutexGuard) drops here, releasing the turn lock.
        });

        // The returned stream drains the per-turn channel, mapping events to
        // `Update`s and terminating after the Done.
        let stream =
            futures::stream::unfold((rx, false, rich_sink), |(mut rx, done, sink)| async move {
                if done {
                    return None;
                }

                loop {
                    match rx.recv().await {
                        Some(TurnEvent::Rich(kind)) => {
                            if let Some(sink) = &sink {
                                sink.record(kind);
                            }
                            continue;
                        }
                        Some(TurnEvent::Text(t)) => {
                            return Some((Ok(Update::Text(t)), (rx, false, sink)));
                        }
                        Some(TurnEvent::FinalAnswer(t)) => {
                            return Some((Ok(Update::FinalAnswer(t)), (rx, false, sink)));
                        }
                        Some(TurnEvent::Usage(snap)) => {
                            return Some((Ok(Update::Usage(snap)), (rx, false, sink)));
                        }
                        Some(TurnEvent::Done(u)) => return Some((Ok(u), (rx, true, sink))),
                        // Terminal failure: yield the Err as the final stream item, then
                        // end. Downstream re-yields the Err → producer marks `errored` →
                        // terminal frame is `TaskOutcome::Failed` (the correct path).
                        Some(TurnEvent::Failed(e)) => return Some((Err(e), (rx, true, sink))),
                        // Channel closed without a Done/Failed (driver dropped) — terminate.
                        None => return None,
                    }
                }
            });

        Ok(Box::pin(stream))
    }
}

#[async_trait]
impl AgentBackend for AcpBackend {
    async fn prompt(
        &self,
        session: &SessionId,
        parts: Vec<bridge_core::domain::Part>,
    ) -> Result<BackendStream, BridgeError> {
        self.prompt_inner(
            session,
            parts,
            None,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
            Arc::new(NoopAttemptRecorder),
            Arc::new(SharedTurnEvidence::unsupported()),
        )
        .await
    }

    async fn prompt_observed(
        &self,
        session: &SessionId,
        parts: Vec<bridge_core::domain::Part>,
        sink: Arc<dyn RichEventSink>,
    ) -> Result<BackendStream, BridgeError> {
        self.prompt_inner(
            session,
            parts,
            Some(sink),
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
            Arc::new(NoopAttemptRecorder),
            Arc::new(SharedTurnEvidence::unsupported()),
        )
        .await
    }

    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<bridge_core::domain::Part>,
        observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        self.prompt_inner(
            session,
            parts,
            observers.rich,
            observers.diagnostic,
            observers.activity,
            observers.terminal_evidence,
        )
        .await
    }

    fn prefix_attestation_capability(&self) -> PrefixAttestationCapability {
        self.prefix_attestation_capability.clone()
    }

    fn terminal_evidence_capability(&self) -> EvidenceCapability {
        self.terminal_evidence_capability
    }

    fn bridge_owned_acp_child_liveness(&self) -> bridge_core::terminal_evidence::AcpChildLiveness {
        owned_child_liveness(&self.supervised)
    }

    async fn configure_turn(&self, session: &SessionId, meta: TurnMeta) {
        self.pending_turn_meta
            .lock()
            .expect("pending_turn_meta lock")
            .insert(session.clone(), meta);
    }

    async fn configure_turn_liveness(&self, session: &SessionId, liveness: TurnLivenessRequestV1) {
        self.pending_turn_liveness
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session.clone(), liveness);
    }

    /// Cancel the in-flight turn for the bridge session.
    ///
    /// Spec §5.3 / Codex finding 2: cancellation COMPLETION is the prompt RESULT
    /// arriving on the `BackendStream` with `stopReason:"cancelled"` (→
    /// `Update::Done{"cancelled"}`), NOT the act of sending this notification.
    /// This method's job is therefore twofold:
    ///
    /// 1. `request_cancel` sends `session/cancel` for the in-flight turn's agent
    ///    session (honoring the create/cancel latch race). A well-behaved agent
    ///    then returns `StopReason::Cancelled`, the driver emits
    ///    `Update::Done{"cancelled"}`, and the caller's stream completes — that
    ///    completion is the contract, owned by the prompt driver (Task 3).
    ///
    /// 2. HUNG-AGENT bound: a real agent might NEVER return after `session/cancel`,
    ///    leaving the driver parked on `send_request` while it holds the per-turn
    ///    lock and the caller's stream hangs forever. So if an in-flight turn does
    ///    not complete within [`AcpConfig::cancel_grace`], we ESCALATE by
    ///    terminating the agent process (`escalate_terminate`): killing it closes
    ///    the stdio pipes → `send_request` errors → the driver surfaces `Err`,
    ///    releases the lock, and the stream ends. We detect "turn completed" by
    ///    re-acquiring the per-session `turn_lock` (the driver holds it for the
    ///    whole turn and drops it on EVERY exit), so a successful lock-acquire
    ///    within grace means the turn finished and no escalation is needed.
    ///
    /// The grace watcher runs on a detached task so `cancel` stays prompt (it does
    /// not block the caller for the grace window). If no turn is in flight (the
    /// lock is free right now), there is nothing to bound and we skip the watcher.
    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
        self.cancel_inner(session)
            .await
            .map(|_| ())
            .map_err(|failure| failure.error)
    }

    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        let supervised = self
            .supervised
            .lock()
            .map_err(|_| BridgeError::agent_crashed("ACP supervised process lock is poisoned"))?;
        let supervised = supervised
            .as_ref()
            .ok_or(BridgeError::ResourceFlightUnsupported)?;
        Ok(if supervised.is_legacy_v2() {
            BackendResourceFlightV1::LegacyV2
        } else {
            BackendResourceFlightV1::ProtectedV3
        })
    }

    fn attach_resource_flight_owner_v1(
        &self,
        session: &SessionId,
    ) -> Result<BackendResourceFlightV1, BridgeError> {
        // Load-bearing: re-read after attachment so a missing supervisor cannot
        // turn the helper's no-op `None` branch into successful public exposure.
        // Keep this check adjacent to the attachment.
        self.attach_process_flight_owner(session)?;
        self.resource_flight_v1()
    }

    fn transfer_cleanup_deadline_v1(
        &self,
        _session: &SessionId,
        reason: BoundedRecoveryReasonV1,
    ) -> Result<CleanupDeadlineTransferV1, BridgeError> {
        self.supervised
            .lock()
            .map_err(|_| BridgeError::agent_crashed("ACP supervised process lock is poisoned"))?
            .as_ref()
            .ok_or(BridgeError::ResourceFlightUnsupported)?
            .transfer_cleanup_deadline(reason)
            .map_err(|error| BridgeError::agent_crashed(error.to_string()))
    }

    async fn cancel_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<(), BridgeError> {
        let lifecycle = self.operation_lifecycle(session, observer).await;
        lifecycle
            .record(
                DiagnosticPhase::Teardown,
                PhaseStatus::Started,
                None,
                Some("acp.teardown.cancel"),
                None,
            )
            .await?;
        let dispatch = match self.cancel_inner(session).await {
            Ok(dispatch) => dispatch,
            Err(TeardownFailure {
                error,
                prompt_may_have_been_accepted,
            }) => {
                return Err(lifecycle
                    .failure(
                        DiagnosticPhase::Teardown,
                        None,
                        DiagnosticFailureClass::Transport,
                        FailureDisposition::Fatal,
                        "acp.teardown.cancel_failed",
                        "ACP session cancellation failed",
                        Some(error.to_string()),
                        prompt_may_have_been_accepted,
                        None,
                        None,
                        None,
                    )
                    .await)
            }
        };
        let completion_code = match dispatch {
            CancelDispatch::Delivered => "acp.teardown.cancelled",
            CancelDispatch::Latched => "acp.teardown.cancel_latched",
        };
        lifecycle
            .record(
                DiagnosticPhase::Teardown,
                PhaseStatus::Completed,
                None,
                Some(completion_code),
                None,
            )
            .await
    }

    /// Stash the per-session spec (Increment 3b/session-cwd). Dispatch (T10) calls
    /// this BEFORE the first prompt for a session; [`Self::ensure_session_for`] reads
    /// the stash at lazy mint (keyed by the bridge `SessionId`) and applies
    /// `mode`/`model`/`effort` from `spec.config`. Insert-or-replace, so a
    /// re-`configure_session` with fresh spec (e.g. after a live registry edit) takes
    /// effect on the NEXT mint. Cheap + non-async under a plain `Mutex`.
    async fn configure_session(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<(), BridgeError> {
        if let Ok(mut m) = self.session_cfg.lock() {
            m.insert(
                session.clone(),
                SessionConfigStash {
                    spec: spec.clone(),
                    bound_mcp: None,
                },
            );
        }
        Ok(())
    }

    async fn configure_bound_session(
        &self,
        session: &SessionId,
        spec: &BoundSessionSpecV1,
    ) -> Result<(), BridgeError> {
        let frozen = spec.provider_effect.frozen();
        let cwd = spec
            .session
            .cwd
            .as_ref()
            .ok_or(BridgeError::ConfigMismatch {
                field: "bound_session_cwd",
            })?;
        if cwd != &frozen.effect.effective_session_cwd
            || cwd != frozen.checkout.effective_cwd()
            || frozen.effect.mcp_delivery_digest != *spec.provider_effect.delivery().digest()
        {
            return Err(BridgeError::ConfigMismatch {
                field: "bound_provider_effect",
            });
        }
        let bound_mcp = match spec.provider_effect.delivery().payload() {
            BoundMcpDeliveryPayloadV1::Acp(servers) => servers.clone(),
            BoundMcpDeliveryPayloadV1::CodexNative(_)
            | BoundMcpDeliveryPayloadV1::KiroNative { .. } => Vec::new(),
        };
        self.session_cfg
            .lock()
            .map_err(|_| BridgeError::InvalidStateTransition)?
            .insert(
                session.clone(),
                SessionConfigStash {
                    spec: spec.session.clone(),
                    bound_mcp: Some(bound_mcp),
                },
            );
        Ok(())
    }

    fn session_catalog(&self, session: &SessionId) -> Option<AgentCaps> {
        self.session_catalogs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session)
            .cloned()
    }

    /// Drop the per-session config stash entry when a task/session ends (T11
    /// inbound-binding eviction). A no-op if `session` was never configured. We
    /// intentionally do NOT touch the agent-side `sessions` map here: the ACP
    /// connection multiplexes all sessions and tearing the agent session down is
    /// the retirement/`Drop` path's concern, not per-session config forgetting.
    async fn forget_session(&self, session: &SessionId) {
        if let Ok(mut m) = self.session_cfg.lock() {
            m.remove(session);
        }
        self.pending_turn_meta
            .lock()
            .expect("pending_turn_meta lock")
            .remove(session);
        self.take_pending_turn_liveness(session);
    }

    async fn forget_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.forget_session(session).await;
        Ok(BackendCleanupDispositionV1::Complete)
    }

    async fn forget_session_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        let lifecycle = self.operation_lifecycle(session, observer).await;
        lifecycle
            .record(
                DiagnosticPhase::Teardown,
                PhaseStatus::Started,
                None,
                Some("acp.teardown.forget"),
                None,
            )
            .await?;
        self.forget_session(session).await;
        lifecycle
            .record(
                DiagnosticPhase::Teardown,
                PhaseStatus::Completed,
                None,
                Some("acp.teardown.forgotten"),
                None,
            )
            .await?;
        Ok(BackendCleanupDispositionV1::Complete)
    }

    /// Re-apply warm-session model/effort against the cached ACP config surface.
    /// cwd/mode are mint-only here; callers route those before asking for a warm
    /// reconcile.
    async fn rejected_turn_drained(&self, session: &SessionId, model: &str) -> bool {
        let sessions = self.sessions.lock().await;
        let Some(entry) = sessions.get(session) else {
            return false;
        };
        let Ok(_idle) = entry.turn_lock.try_lock() else {
            return false;
        };
        entry.agent_id.get().is_some()
            && !entry.cancel_requested.load(Ordering::Acquire)
            && entry.turn_accepted.lock().is_ok_and(|turn| turn.is_none())
            && self
                .session_catalog(session)
                .is_some_and(|caps| caps.current_model.as_deref() == Some(model))
    }

    async fn reconcile_config(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<ReconcileOutcome, BridgeError> {
        // The only lookup of `session` here: both branches act on this entry.
        let entry = self.session_entry(session).await?;
        if entry.agent_id.get().is_none() {
            self.configure_session(session, spec).await?;
            let _aid = self.ensure_session_for(session, &entry).await?;
            return Ok(ReconcileOutcome::Applied);
        }

        // Already minted (checked above): read the live id DIRECTLY from this entry. Do NOT resolve
        // `session` again (a second lookup races `release_session` and can land on a replacement
        // entry), and do NOT go through `ensure_session_for` (it re-runs the `minted_cwd`
        // immutability guard). We only reconcile model/effort on the live session.
        let aid =
            entry.agent_id.get().cloned().ok_or_else(|| {
                BridgeError::agent_crashed("warm reconcile: agent session vanished")
            })?;
        let _g = Arc::clone(&entry.turn_lock).lock_owned().await;
        let surface = entry
            .config_surface
            .lock()
            .expect("config_surface lock")
            .clone()
            .unwrap_or_default();
        let agent_id = self
            .config
            .as_ref()
            .map(|c| c.agent_id.clone())
            .unwrap_or_default();
        let cx = self.cx()?;
        match Self::apply_model_effort(
            cx,
            &aid,
            &agent_id,
            &surface,
            spec.config.model.as_deref(),
            spec.config.effort,
            ApplyPurpose::Warm,
        )
        .await
        {
            Ok((refreshed, _)) => {
                let redactor = self.process_catalog_redactor_for_operation(session).await;
                let mut catalog = caps_from_config_options(&refreshed.opts);
                Self::merge_session_models(&mut catalog, refreshed.models.clone());
                if refreshed.model_unconfirmed {
                    catalog.current_model = None;
                }
                Self::sanitize_catalog_current_model(&mut catalog, &redactor);
                let mut catalogs = self
                    .session_catalogs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(previous) = catalogs.get(session) {
                    catalog.modes = previous.modes.clone();
                    catalog.current_mode = previous.current_mode.clone();
                }
                catalogs.insert(session.clone(), catalog);
                *entry.config_surface.lock().expect("config_surface lock") = Some(refreshed);
                Ok(ReconcileOutcome::Applied)
            }
            Err(ApplyConfigError::NotAdvertised(b)) => {
                let _ = b;
                AcpTraceEvent::WarmConfigNotAdvertised.emit();
                Ok(ReconcileOutcome::NotAdvertised)
            }
            Err(ApplyConfigError::Rejected(b)) => {
                let _ = b;
                AcpTraceEvent::WarmConfigRejected.emit();
                Ok(ReconcileOutcome::Rejected)
            }
        }
    }

    fn fork_support(&self) -> Result<(), ForkRefusal> {
        // A containerized reader's sessions are not forkable for now: the fork would have to be
        // proven against the container's mounted cwd and credentials, not just the host path.
        if self.container_reap.is_some()
            || self
                .config
                .as_ref()
                .is_some_and(|config| config.container.is_some())
        {
            return Err(ForkRefusal::BackendUnsupported);
        }
        match self.agent_capabilities() {
            Some(c) if c.session_capabilities.fork.is_some() => Ok(()),
            _ => Err(ForkRefusal::AdapterUnsupported),
        }
    }

    /// Fork `source` into `target` with one `session/fork` of the source's agent session. Every
    /// refusal returns before the request is sent and leaves the source untouched.
    async fn fork_session(
        &self,
        source: &SessionId,
        target: &SessionId,
    ) -> Result<(), BridgeError> {
        let refuse = |reason| BridgeError::ForkRefused { reason };
        self.fork_support().map_err(refuse)?;
        let source_entry = self
            .sessions
            .lock()
            .await
            .get(source)
            .cloned()
            // The backend only knows sessions that have taken a turn since they were configured: the
            // session manager owns "unknown context", so a source it handed over that the backend has
            // no entry for has simply not started (a context just compacted or reset, for one).
            .ok_or(refuse(ForkRefusal::SourceNotStarted))?;
        if source_entry.is_released() {
            return Err(refuse(ForkRefusal::SourceExpired));
        }
        let source_id = source_entry
            .agent_id
            .get()
            .cloned()
            .ok_or(refuse(ForkRefusal::SourceNotStarted))?;
        // Sibling forks of one source go one `session/fork` at a time; their turns then run freely.
        // The wait for this fork's turn is not part of its deadline: a burst of healthy forks
        // queues as long as it takes, while each holder is bounded by its own deadline below.
        let serial = Arc::clone(&source_entry.fork_serial).lock_owned().await;
        // One deadline bounds this fork's own setup once it holds the queue: the `session/fork`
        // answer and the target's configuration (see [`ForkMint`]), so a stalled adapter holds
        // the source and the queue for at most one `fork_timeout` per fork.
        let deadline = tokio::time::Instant::now()
            + self
                .config
                .as_ref()
                .map_or(DEFAULT_FORK_TIMEOUT, |config| config.fork_timeout);
        if source_entry.is_released() {
            return Err(refuse(ForkRefusal::SourceExpired));
        }
        // Only a settled source forks. The lock is then held until the adapter has answered, so a
        // turn that starts meanwhile queues behind the copy instead of changing what is copied.
        let source_turn = Arc::clone(&source_entry.turn_lock)
            .try_lock_owned()
            .map_err(|_| refuse(ForkRefusal::SourceBusy))?;
        let target_entry = self.session_entry(target).await?;
        let snapshot = self.session_config_snapshot(target)?;
        self.mint_session_observed(
            target,
            &target_entry,
            Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default()),
            snapshot,
            Some(ForkMint {
                deadline,
                source_id,
                source_turn,
                serial,
            }),
        )
        .await
        .map(|_| ())
    }

    fn capabilities(&self) -> AgentSessionCaps {
        match self.agent_capabilities() {
            Some(c) => AgentSessionCaps {
                load_session: c.load_session,
                resume: c.session_capabilities.resume.is_some(),
                close: c.session_capabilities.close.is_some(),
                list: c.session_capabilities.list.is_some(),
                delete: false,
            },
            None => AgentSessionCaps::default(),
        }
    }

    /// Release a warm ACP session: best-effort cancel any in-flight turn, drop the
    /// agent-side `AgentSession` (a later reuse re-mints a fresh `session/new`), drop
    /// the config stash, and send a best-effort `session/close` for what was minted when
    /// the agent advertises it. Does NOT `retire()` the shared process (warm for serve's
    /// lifetime, shared across sessions). [Slice 0]
    async fn release_session(&self, session: &SessionId) {
        let _ = self.release_session_checked(session).await;
    }

    async fn release_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        // ACP multiplexes every bridge session over one process. Releasing a
        // session must clear only that session; process/container ownership is
        // retired by `retire`, escalation, spawn-failure cleanup, or `Drop`.
        self.release_session_result(session)
            .await
            .map_err(|failure| failure.error)
            .map(|()| BackendCleanupDispositionV1::Complete)
    }

    async fn release_session_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        let lifecycle = self.operation_lifecycle(session, observer).await;

        lifecycle
            .record(
                DiagnosticPhase::Teardown,
                PhaseStatus::Started,
                None,
                Some("acp.teardown.release"),
                None,
            )
            .await?;
        let release_result = self.release_session_result(session).await;

        if let Err(TeardownFailure {
            error,
            prompt_may_have_been_accepted,
        }) = release_result
        {
            return Err(lifecycle
                .failure(
                    DiagnosticPhase::Teardown,
                    None,
                    DiagnosticFailureClass::Transport,
                    FailureDisposition::Fatal,
                    "acp.teardown.release_failed",
                    "ACP session release failed",
                    Some(error.to_string()),
                    prompt_may_have_been_accepted,
                    None,
                    None,
                    None,
                )
                .await);
        }
        lifecycle
            .record(
                DiagnosticPhase::Teardown,
                PhaseStatus::Completed,
                None,
                Some("acp.teardown.released"),
                None,
            )
            .await?;
        Ok(BackendCleanupDispositionV1::Complete)
    }

    /// Graceful async teardown of the agent process (Increment 3b §5.4).
    /// Idempotence comes from cloning the same `OwnedProcessTreeV1` capability
    /// and joining its flight: resolve race-loss and registry retirement may
    /// call concurrently, but one drives signals and every peer shares the
    /// result. The fence closes first so no active lease installs new work.
    async fn retire(&self) -> Result<(), BridgeError> {
        Self::close_connection_fence(&self.dispatch_gate, &self.unavailable);
        // Registry retirement must select/start process-owned container cleanup
        // before the cancellable graceful process termination await.
        let container = self.container_reap.clone();
        AcpBackend::reap_container(&container, &self.reaped);
        let sup = self
            .supervised
            .lock()
            .ok()
            .and_then(|g| g.as_ref().cloned());
        if let Some(sup) = sup {
            let termination = sup.terminate(self.cancel_grace()).await;
            if process_action_failed(&termination) {
                let detail = termination.err().map_or_else(
                    || "failed disposition".to_owned(),
                    |error| error.to_string(),
                );
                return Err(BridgeError::agent_crashed(format!(
                    "ACP process retirement refused by retained process flight: {detail}"
                )));
            }
        }
        Ok(())
    }
}

impl Drop for AcpBackend {
    /// Site D: plain backend drop joins or refuses a protected V3 flight before
    /// field destruction. Legacy V2 deliberately does not initiate termination
    /// here: dropping its final capability retains the historical one-stage
    /// process-group SIGKILL leak backstop.
    fn drop(&mut self) {
        let process = self
            .supervised
            .lock()
            .ok()
            .and_then(|supervised| supervised.as_ref().cloned());
        if let Some(process) = process {
            let final_drop = process.final_drop_join_or_refuse();
            record_backend_final_drop_process_action(&final_drop);
        }
        let container = self.container_reap.clone();
        AcpBackend::reap_container(&container, &self.reaped);
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "acp_backend_tests.rs"]
mod tests;
