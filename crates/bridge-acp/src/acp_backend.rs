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
    is_unsupported_effort_error, model_id_effort, model_options, model_values, resolve_effort,
    resolve_model_options, resolve_model_state, EffortDecision, ModelDecision,
    ModelResolutionError, ModelSelectOption, EFFORT_ORDER,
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

mod agent_backend_impl;
mod protocol;
mod session_state;
mod turn_watch;

use protocol::*;
pub use protocol::{
    PrefixAttestationTransport, SetSessionModelRequest, SetSessionModelResponse,
    UsageAwarePromptRequest, UsageAwarePromptResponse,
};
use session_state::*;
use turn_watch::*;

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
        if let Some((config_id, current, options)) = model_options(opts0) {
            return match Self::resolve_model_options_or_invalid(agent_id, model, &options)? {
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
    fn resolve_model_options_or_invalid(
        agent_id: &str,
        model: Option<&str>,
        options: &[ModelSelectOption],
    ) -> Result<ModelDecision, BridgeError> {
        resolve_model_options(model, options).map_err(|err| match err {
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
