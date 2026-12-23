// ports.rs — port traits for bridge-core (spec §4.2).
// All traits live here so adapter crates depend on core, never the reverse.

use crate::{attestation::*, domain::*, error::BridgeError, ids::*};
pub use futures::Stream;
use std::pin::Pin;
use std::time::Duration;

use crate::orch::UsageSnapshot;

// Bring new domain types into scope for the registry/config-source traits.
use crate::domain::{AgentEntry, RegistrySnapshot};

/// Wire spelling of the ACP `StopReason::Cancelled` stop-reason string.
///
/// Both the ACP adapter (`bridge-acp`) and the domain translator (`bridge-core`)
/// must agree on this one value: the adapter emits it into `Update::Done`; the
/// translator matches it to drive `TaskOutcome::Canceled`. A single const here
/// is the ONE source of truth — drift between producer and consumer is impossible.
pub const STOP_REASON_CANCELLED: &str = "cancelled";

/// Streaming update from an agent backend.
#[derive(Debug)]
pub enum Update {
    Text(String),
    FinalAnswer(String),
    Permission(PermissionRequest),
    Usage(crate::orch::UsageSnapshot),
    Done {
        stop_reason: String,
        prefix_attestation: PrefixAttestationStatus,
    },
}

/// A pinned, boxed stream of `Result<Update, BridgeError>` items. Send-safe.
pub type BackendStream = Pin<Box<dyn Stream<Item = Result<Update, BridgeError>> + Send>>;

impl Update {
    #[must_use]
    pub fn done(stop_reason: impl Into<String>) -> Self {
        Self::Done {
            stop_reason: stop_reason.into(),
            prefix_attestation: PrefixAttestationStatus::default(),
        }
    }

    #[must_use]
    pub fn done_with_attestation(
        stop_reason: impl Into<String>,
        prefix_attestation: PrefixAttestationStatus,
    ) -> Self {
        Self::Done {
            stop_reason: stop_reason.into(),
            prefix_attestation,
        }
    }
}

#[async_trait::async_trait]
pub trait RichEventSink: Send + Sync {
    fn record(&self, kind: crate::orch::OrchEventKind);
    async fn flush(&self) -> Result<(), BridgeError>;

    fn attempt_recorder(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::attempt_activity::AttemptRecorder>> {
        None
    }

    fn terminal_evidence_for_turn(
        &self,
        _capability: crate::terminal_evidence::EvidenceCapability,
        _generation: u64,
        _session_id: &str,
        _turn_id: &str,
    ) -> Result<
        Option<std::sync::Arc<dyn crate::terminal_evidence::TerminalEvidenceSink>>,
        BridgeError,
    > {
        Ok(None)
    }
}

pub trait RichEventSinkFactory: Send + Sync {
    fn make(&self, node: &NodeId) -> std::sync::Arc<dyn RichEventSink>;

    /// Return the attempt's identity-bearing monotonic source when this factory owns one.
    /// Factory wrappers must forward it so downstream consumers do not create a second epoch.
    fn monotonic_clock(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::attempt_activity::MonotonicClock>> {
        None
    }
}

/// Operation-scoped lifecycle diagnostic sink.
///
/// Implementations validate transition grammar before accepting an event. A
/// durable implementation returns persistence failures to the lifecycle owner;
/// callers must not turn them into best-effort logging.
#[async_trait::async_trait]
pub trait DiagnosticObserver: Send + Sync {
    /// Whether this operation explicitly opted into bounded best-effort-redacted process stderr text.
    /// Durable observers stay metadata-only through the default. Implementations must never infer this
    /// from logging configuration, caller metadata, or the mere availability of a stderr ring.
    fn include_redacted_stderr(&self) -> bool {
        false
    }

    async fn record(&self, event: crate::diagnostics::DiagnosticEvent) -> Result<(), BridgeError>;
}

/// Explicit per-node/attempt diagnostic ownership for workflow execution.
/// Correlation ids and rich-event availability never select journal authority.
pub trait DiagnosticObserverFactory: Send + Sync {
    fn make(&self, node: &NodeId, attempt: u32) -> std::sync::Arc<dyn DiagnosticObserver>;
}

/// Composite prompt observers. This keeps the existing rich-event API intact
/// while allowing adapters to opt into lifecycle diagnostics independently.
#[derive(Clone)]
pub struct BackendObservers {
    pub diagnostic: std::sync::Arc<dyn DiagnosticObserver>,
    pub rich: Option<std::sync::Arc<dyn RichEventSink>>,
    pub activity: std::sync::Arc<dyn crate::attempt_activity::AttemptRecorder>,
    pub terminal_evidence: std::sync::Arc<dyn crate::terminal_evidence::TerminalEvidenceSink>,
}

impl BackendObservers {
    pub fn new(
        diagnostic: std::sync::Arc<dyn DiagnosticObserver>,
        rich: Option<std::sync::Arc<dyn RichEventSink>>,
    ) -> Self {
        Self {
            diagnostic,
            rich,
            activity: std::sync::Arc::new(crate::attempt_activity::NoopAttemptRecorder),
            terminal_evidence: std::sync::Arc::new(
                crate::terminal_evidence::SharedTurnEvidence::unsupported(),
            ),
        }
    }

    pub fn diagnostic_only(diagnostic: std::sync::Arc<dyn DiagnosticObserver>) -> Self {
        Self::new(diagnostic, None)
    }

    pub fn with_attempt_telemetry(
        mut self,
        activity: std::sync::Arc<dyn crate::attempt_activity::AttemptRecorder>,
        terminal_evidence: std::sync::Arc<dyn crate::terminal_evidence::TerminalEvidenceSink>,
    ) -> Self {
        self.activity = activity;
        self.terminal_evidence = terminal_evidence;
        self
    }
}

/// Why a caller is asking for its checkout to be preserved (R2f1b §5.1, slice 2c1).
///
/// Deliberately only the two triggers a *caller* can legitimately declare. The other four
/// `PreservationReasonV1` values (`AmbiguousCleanup`, `MaterializationInFlight`,
/// `PostConditionDisagreement`, `RemovalFailed`) are writer-internal conclusions about what the
/// filesystem did, and a caller that could name them could durably assert a fact it never
/// observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckoutPreservationReasonV1 {
    /// The owning node reached a failure terminal.
    NodeFailure,
    /// The run, node, or session was cancelled.
    Cancellation,
}

/// What the preservation barrier did — the answer §5.1 step 7 requires ("Return `Preserved` /
/// `Partial` / `Unknown`. Never call provider remove, reset, clean, checkout, or prune").
///
/// §5.1 step 5 — "mark the live lease transferred to recovery ownership" — is **not** performed by
/// this slice and is not represented here. Recovery-lease acquisition and transfer is the
/// claim-exchange mechanism, which §5.8 and the slice-2 split both assign to 2d; naming it as
/// absent rather than leaving the gap silent, because a reader comparing this enum against §5.1's
/// seven steps would otherwise have to guess whether step 5 was folded into step 4.
///
/// **No arm authorizes deletion, and there is deliberately no arm that could.** The exhaustive
/// match in [`Self::is_protective`] mirrors `CustodySweepDispositionV1::authorizes_checkout_removal`
/// and `CustodyRecordPresenceV1::authorizes_checkout_removal`: adding a permissive arm must be a
/// decision, not an omission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutPreservationV1 {
    /// This backend has no custody-governed checkout for the session. The default answer, and the
    /// truthful one for every backend that owns no checkout at all.
    NoCheckoutUnderCustody,
    /// A durable preserved claim exists. Terminal for R2f1b: only an R2f2 disposition releases it.
    Preserved,
    /// Durably typed as unknown. Protective, and never a licence to infer permission to delete.
    Unknown(String),
    /// The transition's outcome could not be determined (e.g. a rename committed but its parent
    /// sync did not). The record on disk is protective in either direction — §5.7 "claim renamed,
    /// parent sync ambiguous".
    Ambiguous(String),
    /// Nothing was published and the prior state stands (a contended cell, an unreadable record,
    /// missing retained identities). Also protective.
    Refused(String),
}

impl CheckoutPreservationV1 {
    /// Every arm is protective; none licenses a removal. Exhaustive on purpose.
    #[must_use]
    pub fn is_protective(&self) -> bool {
        match self {
            Self::NoCheckoutUnderCustody
            | Self::Preserved
            | Self::Unknown(_)
            | Self::Ambiguous(_)
            | Self::Refused(_) => true,
        }
    }
}

/// The workflow-level checkout disposition of R2f1b §5.1 (slice 2c2).
///
/// > "A node-local success is **not** a checkout disposition. It settles the node session but
/// > leaves its checkout `LiveProtected` under a workflow-level disposition flight. After every
/// > node is terminal, an all-healthy global workflow outcome may mint deletion capabilities and
/// > perform the existing normal success cleanup. Any failed, degraded, canceled, timed-out,
/// > mechanically impossible, or cleanup-ambiguous global outcome runs `preserve_after_cancel` for
/// > **every materialized checkout**, including nodes that completed earlier."
///
/// **Why one method with an outcome argument rather than two methods.** The deletion path must be
/// impossible to reach without asserting global health, and a separate `delete_checkout_v1` would
/// be reachable by a caller that simply never thought about the outcome. Here the caller cannot
/// call the settlement at all without naming which of the two worlds it is in, and every value
/// other than [`Self::GloballyHealthy`] carries a preservation reason — so the *shape* of a
/// forgotten or mistaken call is preservation, which is the protective direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkflowCheckoutOutcomeV1 {
    /// Every node reached a healthy terminal, no cleanup failed, and the run was not cancelled.
    /// **The only value that can mint deletion authority anywhere in the system.**
    GloballyHealthy,
    /// Anything else — failed, degraded, canceled, timed-out, mechanically impossible, or
    /// cleanup-ambiguous. Runs preservation for the checkout.
    NotHealthy(CheckoutPreservationReasonV1),
}

impl WorkflowCheckoutOutcomeV1 {
    /// May this outcome mint deletion authority? Exhaustive on purpose: a new arm must be
    /// classified by decision, not by falling through a wildcard into "deletable".
    #[must_use]
    pub fn authorizes_deletion(self) -> bool {
        match self {
            Self::GloballyHealthy => true,
            Self::NotHealthy(_) => false,
        }
    }
}

/// What the workflow-level settlement did with one checkout.
///
/// [`Self::Removed`] and [`Self::RemovedRecordAmbiguous`] both mean the checkout is gone and are
/// reachable only through a consumed `DeletionCapabilityV1`. The latter preserves the distinction
/// that its `Removed` tombstone publication could not be verified; every other arm is protective.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutSettlementV1 {
    /// This backend has no custody-governed checkout for the session — the truthful answer for
    /// every V2 checkout and every backend that owns none. **No effect of any kind.**
    NoCheckoutUnderCustody,
    /// A capability was minted, consumed, and the checkout removed; the record is its tombstone.
    Removed,
    /// The checkout was verified absent, but its `Removed` tombstone parent sync was ambiguous.
    /// The map is cleared because the checkout is gone; only durable-record evidence is unknown.
    RemovedRecordAmbiguous(String),
    /// A durable preservation exists for the checkout (settled now, including
    /// `PreservationUnknown`, or already settled).
    Preserved,
    /// The checkout was deliberately kept: the mint refused, the deletion gate refused, or a
    /// removal did not verifiably complete. Recovery-owned, never lost.
    Retained(String),
    /// A custody publication's outcome could not be determined. Protective in every direction.
    Ambiguous(String),
    /// Nothing was attempted (a retiring backend, an unreadable record). The prior state stands.
    Refused(String),
}

impl CheckoutSettlementV1 {
    /// Did this settlement actually remove the checkout? Exhaustive, mirroring
    /// `CustodySweepDispositionV1::authorizes_checkout_removal`.
    #[must_use]
    pub fn removed_the_checkout(&self) -> bool {
        match self {
            Self::Removed | Self::RemovedRecordAmbiguous(_) => true,
            Self::NoCheckoutUnderCustody
            | Self::Preserved
            | Self::Retained(_)
            | Self::Ambiguous(_)
            | Self::Refused(_) => false,
        }
    }
}

/// Process/resource authority exposed by one concrete backend generation.
///
/// `ProtectedV3` means every destructive backend entry point is already wired
/// to the generation's retained flight. This value deliberately carries no
/// signal capability: wrappers may use it only to decide whether they can
/// delegate a destructive call to the backend that owns that capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendResourceFlightV1 {
    LegacyV2,
    ProtectedV3,
}

/// Closed result of backend/session cleanup.
///
/// Protective outcomes are successful settlements, but they are not
/// `Complete`: callers must retain the exact disposition through detached
/// cleanup and terminal projection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackendCleanupDispositionV1 {
    #[default]
    Complete,
    Retained,
    Preserved,
    Unknown,
}

impl BackendCleanupDispositionV1 {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Retained => "retained",
            Self::Preserved => "preserved",
            Self::Unknown => "unknown",
        }
    }

    /// Compose independent inner-resource and outer-custody cleanup without
    /// collapsing a protective result. `Unknown` is most conservative; an
    /// outer preservation outranks a mere retention.
    #[must_use]
    pub const fn combine(self, other: Self) -> Self {
        use BackendCleanupDispositionV1::{Complete, Preserved, Retained, Unknown};
        match (self, other) {
            (Unknown, _) | (_, Unknown) => Unknown,
            (Preserved, _) | (_, Preserved) => Preserved,
            (Retained, _) | (_, Retained) => Retained,
            (Complete, Complete) => Complete,
        }
    }
}

/// Streaming agent backend — adapters implement this; core never depends on adapters.
#[async_trait::async_trait]
pub trait AgentBackend: Send + Sync {
    /// Explicit accounting dispatch, independent of optional observers. Only an outer
    /// accounting decorator accepts this handle; legacy backends refuse it.
    async fn prompt_accounted_v1(
        &self,
        _session: &SessionId,
        _parts: Vec<Part>,
        _attempt: crate::accounting::PreparedUsageAttemptV1,
        _observers: Option<BackendObservers>,
    ) -> Result<BackendStream, BridgeError> {
        Err(BridgeError::StoreFailure)
    }

    async fn prompt(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError>;
    async fn prompt_observed(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        _sink: std::sync::Arc<dyn RichEventSink>,
    ) -> Result<BackendStream, BridgeError> {
        self.prompt(session, parts).await
    }
    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        match observers.rich {
            Some(sink) => self.prompt_observed(session, parts, sink).await,
            None => self.prompt(session, parts).await,
        }
    }
    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError>;
    async fn cancel_observed(
        &self,
        session: &SessionId,
        _observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<(), BridgeError> {
        self.cancel(session).await
    }

    /// Expose whether destructive operations for this backend generation are
    /// protected by a retained-resource flight. Refusing by default prevents
    /// an unmodified forwarding wrapper from silently authorizing a signal.
    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        Err(BridgeError::ResourceFlightUnsupported)
    }

    /// Attach a session owner to this generation before provider work. The
    /// returned mode is the exact generation that accepted the owner. Defaults
    /// refuse for the same reason as [`Self::resource_flight_v1`].
    fn attach_resource_flight_owner_v1(
        &self,
        _session: &SessionId,
    ) -> Result<BackendResourceFlightV1, BridgeError> {
        Err(BridgeError::ResourceFlightUnsupported)
    }

    fn transfer_cleanup_deadline_v1(
        &self,
        _session: &SessionId,
        _reason: crate::resource_flight::BoundedRecoveryReasonV1,
    ) -> Result<crate::retained_resource_flight::CleanupDeadlineTransferV1, BridgeError> {
        Err(BridgeError::ResourceFlightUnsupported)
    }

    /// Prefix-attestation capability for this resolved backend instance. The default is
    /// conservative: unsupported backends keep all text once sanitization is enabled.
    fn prefix_attestation_capability(&self) -> PrefixAttestationCapability {
        PrefixAttestationCapability::default()
    }

    fn terminal_evidence_capability(&self) -> crate::terminal_evidence::EvidenceCapability {
        crate::terminal_evidence::EvidenceCapability::Unsupported
    }

    /// Synchronously sample only the exact bridge-owned ACP child. This is
    /// independent terminal evidence and never determines producer disposition.
    fn bridge_owned_acp_child_liveness(&self) -> crate::terminal_evidence::AcpChildLiveness {
        crate::terminal_evidence::AcpChildLiveness::Unknown
    }

    /// Stash per-turn metadata for the NEXT prompt on this session (Slice 9 — lets the reverse permission
    /// handler build a gen-stamped key). Default: no-op. The producer calls this immediately before `prompt`.
    async fn configure_turn(&self, _session: &SessionId, _meta: crate::permission::TurnMeta) {}

    /// Stash the liveness request for the NEXT prompt on this session when the caller has no
    /// [`crate::permission::TurnMeta`] to stage (a cold served unary turn). A staged `TurnMeta`'s
    /// own `liveness` takes precedence. Default: no-op, so the turn inherits its defaults.
    async fn configure_turn_liveness(
        &self,
        _session: &SessionId,
        _liveness: crate::turn_liveness::TurnLivenessRequestV1,
    ) {
    }

    /// Stash the per-session spec (config + cwd); applied at lazy ACP mint. Default: no-op. [§4.4]
    async fn configure_session(
        &self,
        _session: &SessionId,
        _spec: &crate::domain::SessionSpec,
    ) -> Result<(), BridgeError> {
        Ok(())
    }
    /// Configure a V2 session from one already-frozen provider effect. The default refuses
    /// rather than falling back to `configure_session`, which could re-render MCP or derive a
    /// different checkout after durable identity was committed.
    async fn configure_bound_session(
        &self,
        _session: &SessionId,
        _spec: &crate::execution_policy::BoundSessionSpecV1,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::BoundSessionUnsupported)
    }
    /// Return the bounded model/effort/mode surface retained from this exact live session.
    /// Backends that do not expose a session catalog remain source-compatible and report none.
    fn session_catalog(&self, _session: &SessionId) -> Option<crate::catalog::AgentCaps> {
        None
    }
    /// Drop per-session state (config stash, etc.) when a task/session ends. Default: no-op.
    /// MUST be a trait method — the inbound binding eviction (T11) calls it through `Arc<dyn AgentBackend>`.
    async fn forget_session(&self, _session: &SessionId) {}
    /// Result-bearing, observer-free cleanup used by detached cleanup ownership.
    /// Implementors with fallible teardown override this method; the default
    /// preserves source and behavior compatibility with legacy backends.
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
        _observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.forget_session_checked(session).await
    }
    /// Release a warm session: drop ALL per-session backend state + reap any per-session
    /// resource (e.g. a `:rw` container). Default = `forget_session` (correct for
    /// non-warm/non-process backends). Warm backends override. [Slice 0]
    async fn release_session(&self, session: &SessionId) {
        self.forget_session(session).await;
    }
    /// Result-bearing, observer-free warm release. A cleanup flight owns this
    /// call, while its optional diagnostic waiter retains the operation observer
    /// and records the bounded result after joining.
    async fn release_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.release_session(session).await;
        Ok(BackendCleanupDispositionV1::Complete)
    }
    async fn release_session_observed(
        &self,
        session: &SessionId,
        _observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.release_session_checked(session).await
    }
    /// R2f1b §5.1 step 6 — the PRESERVATION BARRIER. Durably preserve this session's
    /// custody-governed checkout *before* any session or resource death signal.
    ///
    /// Callers on a non-success exit must invoke this **before** `cancel`/`cancel_observed` and
    /// before any `forget_*`/`release_*`, because those are the death signal §5.1 orders it
    /// against. Calling it late is not an error — it is idempotent and a later cleanup flight runs
    /// the same barrier — but the ordering property is only the caller's to hold at the sites where
    /// the caller signals first.
    ///
    /// **The default is a no-op answer, not a refusal, and that is a decision.** §5.4's refusing
    /// defaults exist for methods whose silent absence would let an *effect* happen unguarded; this
    /// method's absence produces no effect at all, and a backend that owns no checkout has nothing
    /// to preserve, so `R2f1bUnsupported` would be a false alarm on 100+ implementations. The
    /// hazard the default does carry is a *forwarding wrapper* that neither preserves nor
    /// delegates. The production spawn factory constructs `WorktreeBackend` directly around its
    /// `AcpBackend`; its separate `ContainerRwBackend` decorator is also constructed around an
    /// `AcpBackend`, never around a custody checkout, so no custody-governed checkout sits below
    /// that non-forwarding wrapper. A future spawn-factory composition that places a wrapper outside
    /// `WorktreeBackend` must forward this method.
    ///
    /// No arm of [`CheckoutPreservationV1`] authorizes a removal.
    async fn preserve_checkout_v1(
        &self,
        _session: &SessionId,
        _reason: CheckoutPreservationReasonV1,
    ) -> CheckoutPreservationV1 {
        CheckoutPreservationV1::NoCheckoutUnderCustody
    }

    /// R2f1b §5.1's WORKFLOW-LEVEL CHECKOUT DISPOSITION (slice 2c2) — the drain from the workflow
    /// executor, which holds `Arc<dyn AgentBackend>` and cannot reach a `WorktreeProvider`, to the
    /// layer that owns the checkout.
    ///
    /// Called once per materialized checkout after **every** node is terminal, with the global
    /// outcome. On [`WorkflowCheckoutOutcomeV1::GloballyHealthy`] the worktree layer may mint a
    /// deletion capability and remove; on anything else it preserves. It is the ONLY caller-facing
    /// entry point anywhere that can lead to a mint.
    ///
    /// # Why a defaulted `AgentBackend` method and not `NodeTurnCleanup`
    ///
    /// `NodeTurnCleanup` cannot carry this. It is a per-node-turn value consumed at that node's
    /// exit (`cleanup_warm_turn` takes it by `Box` and no backend at all), whereas this settlement
    /// runs after the LAST node and must reach checkouts of nodes that finished long before —
    /// including ones whose session a context-free entry already tore down. All seven of its impls
    /// are `#[cfg(test)]`, so it is also not a production drain at all.
    ///
    /// **The default is a no-op answer, not a refusal**, for the same reason
    /// [`Self::preserve_checkout_v1`]'s is: §5.4's refusing defaults exist for methods whose
    /// silent absence lets an *effect* happen unguarded, and this method's absence produces no
    /// effect — the checkout simply stays protected. `R2f1bUnsupported` would be a false alarm on
    /// 100+ implementations that own no checkout. The hazard the default does carry is a
    /// forwarding wrapper that neither settles nor delegates. The production spawn factory constructs
    /// `WorktreeBackend` directly around its `AcpBackend`; its separate `ContainerRwBackend`
    /// decorator is also constructed around an `AcpBackend`, never around a custody checkout, so no
    /// custody-governed checkout sits below that non-forwarding wrapper. A future spawn-factory
    /// composition that places a wrapper outside `WorktreeBackend` must forward this method.
    async fn settle_workflow_checkout_v1(
        &self,
        _session: &SessionId,
        _outcome: WorkflowCheckoutOutcomeV1,
    ) -> CheckoutSettlementV1 {
        CheckoutSettlementV1::NoCheckoutUnderCustody
    }

    /// Affirm that a rejected prompt has drained, with no lingering work,
    /// on this still-live session. Never release or recreate the session here.
    async fn rejected_turn_drained(&self, _session: &SessionId, _model: &str) -> bool {
        false
    }

    /// Reconcile model/effort on a LIVE warm session (Slice 1). Default: NotAdvertised
    /// (non-ACP/non-process backends can't reconcile a live session). cwd/mode are NOT
    /// reconciled here (the caller routes those). [Slice 1]
    async fn reconcile_config(
        &self,
        _session: &SessionId,
        _spec: &crate::domain::SessionSpec,
    ) -> Result<crate::orch::ReconcileOutcome, BridgeError> {
        Ok(crate::orch::ReconcileOutcome::NotAdvertised)
    }
    /// Agent session-lifecycle capabilities (initialize-time). Default: empty. [Slice 1]
    fn capabilities(&self) -> crate::orch::AgentSessionCaps {
        crate::orch::AgentSessionCaps::default()
    }
    /// Whether this backend can fork a warm session into a new one. `Ok` only for a backend that
    /// both implements [`Self::fork_session`] and whose adapter advertised `session/fork`. The
    /// default refuses as an unsupported backend kind, so a wrapper that does not forward this
    /// method can never fork. Checked before any session state is created.
    fn fork_support(&self) -> Result<(), crate::error::ForkRefusal> {
        Err(crate::error::ForkRefusal::BackendUnsupported)
    }
    /// Fork bridge session `source` into the new bridge session `target`: the target starts with a
    /// copy of the source's history, in its own agent session with its own turn lock. `target` must
    /// already be configured ([`Self::configure_session`]) and must not have taken a turn; the fork
    /// applies the target's configured mode/model/effort exactly as a first mint would. Refuses
    /// without sending a prompt when the source is unknown, busy or never started. The default
    /// refuses.
    async fn fork_session(
        &self,
        _source: &SessionId,
        _target: &SessionId,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::ForkRefused {
            reason: crate::error::ForkRefusal::BackendUnsupported,
        })
    }
    /// Freeze every write-capable process before host repository access; resume only before a turn.
    /// Unsupported backends refuse: stream completion alone does not stop background writers.
    async fn set_host_custody(&self, _held: bool) -> Result<(), BridgeError> {
        Err(BridgeError::IdentityUnavailable)
    }

    /// Graceful async teardown (the registry drains leases before calling this). Default: no-op. [§5.4]
    async fn retire(&self) -> Result<(), BridgeError> {
        Ok(())
    }
}

/// Inbound transport abstraction (e.g. A2A JSON-RPC over WebSocket).
#[async_trait::async_trait]
pub trait InboundTransport: Send + Sync {}

/// A pinned, boxed stream of `Result<Event, BridgeError>` items.
pub type DelegationStream =
    Pin<Box<dyn futures::Stream<Item = Result<crate::translator::Event, BridgeError>> + Send>>;

/// The result of delegating: a stream of events plus a watch channel for the peer task id.
pub struct Delegation {
    pub events: DelegationStream,
    pub peer_task: tokio::sync::watch::Receiver<Option<PeerTaskId>>,
}

/// Idempotent notification that an outbound provider request crossed its
/// local dispatch boundary. A transport failure after this callback cannot
/// prove that the remote provider did not accept the request.
pub type ProviderDispatchObserver = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Delegation port — streams tasks to a downstream agent.
#[async_trait::async_trait]
pub trait DelegationPort: Send + Sync {
    async fn delegate(
        &self,
        auth: &AuthContext,
        local_task: &TaskId,
        parts: Vec<Part>,
    ) -> Result<Delegation, BridgeError>;
    async fn delegate_observed(
        &self,
        auth: &AuthContext,
        local_task: &TaskId,
        parts: Vec<Part>,
        dispatched: ProviderDispatchObserver,
    ) -> Result<Delegation, BridgeError> {
        dispatched();
        self.delegate(auth, local_task, parts).await
    }
    async fn cancel(&self, peer_task: &PeerTaskId) -> Result<(), BridgeError>;
}

/// Session store — persists task→session mappings, pending-request state,
/// delegated peer-task ids, and the early-cancel latch.
#[async_trait::async_trait]
pub trait SessionStore: Send + Sync {
    async fn put(&self, task: &TaskId, session: &SessionId) -> Result<(), BridgeError>;
    async fn session_for(&self, task: &TaskId) -> Result<Option<SessionId>, BridgeError>;
    async fn put_pending(&self, task: &TaskId, req: &PendingRequest) -> Result<(), BridgeError>;
    async fn take_pending(&self, task: &TaskId) -> Result<Option<PendingRequest>, BridgeError>;

    /// Persist the downstream peer-task id assigned during delegation.
    async fn set_peer_task(&self, task: &TaskId, peer: &PeerTaskId) -> Result<(), BridgeError>;
    /// Retrieve the peer-task id, if any.
    async fn peer_task_for(&self, task: &TaskId) -> Result<Option<PeerTaskId>, BridgeError>;
    /// Latch the early-cancel flag for this task (idempotent).
    async fn request_cancel(&self, task: &TaskId) -> Result<(), BridgeError>;
    /// Returns `true` if `request_cancel` has been called for this task.
    async fn cancel_requested(&self, task: &TaskId) -> Result<bool, BridgeError>;
    /// Mark this task as a fan-out task (idempotent). Required to distinguish
    /// fan-out tasks from plain delegate tasks (which also have a peer id).
    async fn set_fanout(&self, task: &TaskId) -> Result<(), BridgeError>;
    /// Returns `true` if `set_fanout` has been called for this task.
    async fn is_fanout(&self, task: &TaskId) -> Result<bool, BridgeError>;
}

/// Sync routing decision — no async needed; plain fn.
pub trait RouteDecision: Send + Sync {
    /// Resolve every request-derived route that does not require consulting a
    /// registry default. `None` defers only that default lookup until after a
    /// direct-unary attempt has passed its mandatory identity admission.
    ///
    /// The conservative default preserves released one-method implementors and
    /// defers their entire `route` call until after direct-unary admission. It
    /// deliberately does not call `route` or consult any registry default.
    /// Routers with no default-dependent path may override this with
    /// `self.route(meta).map(Some)`.
    fn route_before_default(&self, _meta: &TaskMeta) -> Result<Option<RouteTarget>, BridgeError> {
        Ok(None)
    }

    fn route(&self, meta: &TaskMeta) -> Result<RouteTarget, BridgeError>;
}

/// Sync policy engine — evaluates a permission request against session context.
pub enum PolicyOutcome {
    Decide(Result<PermissionDecision, BridgeError>),
    Defer,
}

pub trait PolicyEngine: Send + Sync {
    fn decide(
        &self,
        req: &PermissionRequest,
        ctx: &SessionContext,
    ) -> Result<PermissionDecision, BridgeError>;

    fn interactive_decide(&self, req: &PermissionRequest, ctx: &SessionContext) -> PolicyOutcome {
        PolicyOutcome::Decide(self.decide(req, ctx))
    }
}

/// Sync auth middleware — validates an inbound request.
pub trait AuthMiddleware: Send + Sync {
    fn authorize(&self, req: &InboundRequest) -> Result<AuthContext, BridgeError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceParent {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub flags: u8,
}

impl TraceParent {
    pub fn parse_header_value(raw: &str) -> Option<Self> {
        let mut parts = raw.split('-');
        let version = parts.next()?;
        let trace = parts.next()?;
        let span = parts.next()?;
        let flags = parts.next()?;
        let is_lower_hex = |part: &str| {
            part.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        };
        if parts.next().is_some()
            || version != "00"
            || trace.len() != 32
            || span.len() != 16
            || flags.len() != 2
            || !is_lower_hex(trace)
            || !is_lower_hex(span)
            || !is_lower_hex(flags)
        {
            return None;
        }
        let mut trace_id = [0_u8; 16];
        let mut span_id = [0_u8; 8];
        for i in 0..16 {
            trace_id[i] = u8::from_str_radix(&trace[i * 2..i * 2 + 2], 16).ok()?;
        }
        for i in 0..8 {
            span_id[i] = u8::from_str_radix(&span[i * 2..i * 2 + 2], 16).ok()?;
        }
        if trace_id.iter().all(|b| *b == 0) || span_id.iter().all(|b| *b == 0) {
            return None;
        }
        Some(Self {
            trace_id,
            span_id,
            flags: u8::from_str_radix(flags, 16).ok()?,
        })
    }

    pub fn to_header_value(&self) -> String {
        fn hex(bytes: &[u8]) -> String {
            bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
        }
        format!(
            "00-{}-{}-{:02x}",
            hex(&self.trace_id),
            hex(&self.span_id),
            self.flags
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnContext {
    pub turn_id: TurnId,
    pub session_id: ContextId,
    pub task_id: Option<TaskId>,
    pub workflow: Option<String>,
    pub node: Option<String>,
    pub attempt: u32,
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub prompt_id: Option<String>,
    pub traceparent: Option<TraceParent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    AgentCrashed,
    TimedOut,
    Overloaded,
    Config,
    Transport,
    Other,
}

/// Classify a `BridgeError` into a `FailureClass` for observability metrics.
pub fn classify_failure(e: &BridgeError) -> FailureClass {
    match e {
        BridgeError::AgentCrashed { .. } => FailureClass::AgentCrashed,
        BridgeError::AgentFailure { diagnostic } => match diagnostic.class() {
            crate::diagnostics::DiagnosticFailureClass::Config
            | crate::diagnostics::DiagnosticFailureClass::Authentication
            | crate::diagnostics::DiagnosticFailureClass::Model => FailureClass::Config,
            crate::diagnostics::DiagnosticFailureClass::Protocol
            | crate::diagnostics::DiagnosticFailureClass::Transport => FailureClass::Transport,
            crate::diagnostics::DiagnosticFailureClass::AgentProcess
            | crate::diagnostics::DiagnosticFailureClass::ContainerRuntime
            | crate::diagnostics::DiagnosticFailureClass::ContainerImage
            | crate::diagnostics::DiagnosticFailureClass::ContainerNetwork
            | crate::diagnostics::DiagnosticFailureClass::ContainerMount
            | crate::diagnostics::DiagnosticFailureClass::ContainerCredentials => {
                FailureClass::AgentCrashed
            }
            crate::diagnostics::DiagnosticFailureClass::Timeout => FailureClass::TimedOut,
            crate::diagnostics::DiagnosticFailureClass::Overloaded
            | crate::diagnostics::DiagnosticFailureClass::QuotaExhausted
            | crate::diagnostics::DiagnosticFailureClass::RegionRestricted
            | crate::diagnostics::DiagnosticFailureClass::BillingFailure
            | crate::diagnostics::DiagnosticFailureClass::RateLimited
            | crate::diagnostics::DiagnosticFailureClass::ProviderLimit => FailureClass::Overloaded,
            crate::diagnostics::DiagnosticFailureClass::Persistence
            | crate::diagnostics::DiagnosticFailureClass::Canceled
            | crate::diagnostics::DiagnosticFailureClass::Unknown => FailureClass::Other,
        },
        BridgeError::AgentTimedOut | BridgeError::CancelTimeout => FailureClass::TimedOut,
        BridgeError::AgentOverloaded => FailureClass::Overloaded,
        BridgeError::ConfigMismatch { .. }
        | BridgeError::ConfigReseedRequired { .. }
        | BridgeError::ConfigInvalid { .. }
        | BridgeError::UnknownAgent { .. }
        | BridgeError::ModelNotAvailable => FailureClass::Config,
        BridgeError::FrameError | BridgeError::UpstreamA2aError => FailureClass::Transport,
        _ => FailureClass::Other,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Success,
    Failed(FailureClass),
    Canceled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageFinalization {
    TurnFinal,
    TaskFinal,
    Partial,
}

#[derive(Debug)]
pub enum ObsEvent<'a> {
    TaskStarted {
        ctx: &'a TurnContext,
    },
    TaskFinished {
        ctx: &'a TurnContext,
        outcome: &'a TurnOutcome,
    },
    NodeStarted {
        ctx: &'a TurnContext,
    },
    NodeFinished {
        ctx: &'a TurnContext,
        outcome: &'a TurnOutcome,
    },
    TurnStarted {
        ctx: &'a TurnContext,
    },
    TurnFinished {
        ctx: &'a TurnContext,
        latency: Duration,
        ttft: Option<Duration>,
        outcome: &'a TurnOutcome,
    },
    QueueChanged {
        in_flight: u64,
        queued: u64,
        wait: Option<Duration>,
    },
    UsageFinalized {
        ctx: &'a TurnContext,
        usage: Option<&'a UsageSnapshot>,
        fin: UsageFinalization,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum WorkflowObsEvent<'a> {
    Started {
        task_class: &'a str,
        surface: &'a str,
    },
    Finished {
        attempt_id: &'a crate::ids::AttemptId,
        workflow: &'a str,
        task_class: &'a str,
        surface: &'a str,
        policy: &'a str,
        outcome: &'a str,
        telemetry_complete: bool,
        work_seconds: f64,
        end_to_end_seconds: f64,
    },
    /// Balance a previously emitted `Started` event when no trustworthy primary
    /// terminal record can be read. This must not create a terminal counter or
    /// duration sample.
    Stopped {
        task_class: &'a str,
        surface: &'a str,
    },
    TelemetryUnavailable {
        reason: crate::workflow_history::LedgerUnavailableReason,
    },
}

pub trait Observer: Send + Sync {
    fn record(&self, e: &ObsEvent<'_>);
    fn record_workflow(&self, _event: &WorkflowObsEvent<'_>) {}
}

// ─── Registry / config-source ports (Increment 3b §4.5) ──────────────────────

/// Lease guard: while held, a registry slot's active-task count is incremented; decremented on drop. [§4.5]
pub trait Lease: Send + Sync {
    /// True once the slot this lease belongs to has been retired/replaced (config reload).
    /// A warm SessionManager checks this to expire a handle. Default `false`. [Slice 0]
    fn is_retired(&self) -> bool {
        false
    }

    /// Opaque process-local identity of the registry slot this lease pins, when backed by
    /// a live `Registry`. Used to verify that a retained lease still matches the active slot
    /// in the same immutable state snapshot that supplies its billing mapping (Issue #212).
    fn slot_identity(&self) -> Option<usize> {
        None
    }
}

/// Result of resolving an agent: its entry config, the (lazily-spawned) backend, and a lease keeping the slot alive.
pub struct Resolved {
    pub entry: std::sync::Arc<AgentEntry>,
    pub backend: std::sync::Arc<dyn AgentBackend>,
    pub lease: Box<dyn Lease>,
}

/// Opaque process-local identity for one exact registry slot and immutable entry object. It is
/// intentionally non-serializable and never participates in durable provider fingerprints.
pub struct EntryUseTokenV1 {
    slot: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    entry_identity: usize,
    serial: u64,
    registry_generation: Option<u64>,
    billing: Option<crate::accounting::BillingSnapshotV1>,
}

impl std::fmt::Debug for EntryUseTokenV1 {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EntryUseTokenV1")
            .field("serial", &self.serial)
            .field("identity", &"[PROCESS-LOCAL]")
            .finish()
    }
}

impl EntryUseTokenV1 {
    #[must_use]
    pub fn new<T>(slot: std::sync::Arc<T>, entry: &std::sync::Arc<AgentEntry>, serial: u64) -> Self
    where
        T: std::any::Any + Send + Sync,
    {
        Self {
            slot,
            entry_identity: std::sync::Arc::as_ptr(entry) as usize,
            serial,
            registry_generation: None,
            billing: None,
        }
    }

    #[must_use]
    pub fn new_with_billing<T>(
        slot: std::sync::Arc<T>,
        entry: &std::sync::Arc<AgentEntry>,
        serial: u64,
        registry_generation: u64,
        billing: crate::accounting::BillingSnapshotV1,
    ) -> Self
    where
        T: std::any::Any + Send + Sync,
    {
        Self {
            slot,
            entry_identity: std::sync::Arc::as_ptr(entry) as usize,
            serial,
            registry_generation: Some(registry_generation),
            billing: Some(billing),
        }
    }

    #[must_use]
    pub fn downcast_slot<T>(&self) -> Option<std::sync::Arc<T>>
    where
        T: std::any::Any + Send + Sync,
    {
        self.slot.clone().downcast::<T>().ok()
    }

    #[must_use]
    pub fn matches_entry(&self, entry: &std::sync::Arc<AgentEntry>) -> bool {
        self.entry_identity == std::sync::Arc::as_ptr(entry) as usize
    }

    #[must_use]
    pub fn billing_snapshot(&self) -> Option<&crate::accounting::BillingSnapshotV1> {
        self.billing.as_ref()
    }

    /// Registry generation captured atomically with this exact bound entry (Issue #212).
    #[must_use]
    pub fn registry_generation(&self) -> Option<u64> {
        self.registry_generation
    }
}

pub struct BoundEntryUseV1 {
    pub entry: std::sync::Arc<AgentEntry>,
    pub lease: Box<dyn Lease>,
    pub use_token: EntryUseTokenV1,
}

impl BoundEntryUseV1 {
    /// Billing snapshot captured atomically with this exact bound entry generation (Issue #212).
    #[must_use]
    pub fn billing_snapshot(&self) -> Option<&crate::accounting::BillingSnapshotV1> {
        self.use_token.billing_snapshot()
    }

    /// Registry generation captured atomically with this exact bound entry (Issue #212).
    #[must_use]
    pub fn registry_generation(&self) -> Option<u64> {
        self.use_token.registry_generation()
    }
}

impl std::fmt::Debug for BoundEntryUseV1 {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BoundEntryUseV1")
            .field("agent", &self.entry.id)
            .field("use_token", &self.use_token)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
pub trait AgentRegistry: Send + Sync {
    /// Resolve (and lazily spawn) a backend for the given agent id. [§4.5]
    async fn resolve(&self, id: &crate::ids::AgentId) -> Result<Resolved, BridgeError>;
    /// Resolve with operation-scoped lifecycle observation. Existing registries
    /// remain source-compatible and ignore diagnostics through this default.
    async fn resolve_observed(
        &self,
        id: &crate::ids::AgentId,
        _observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<Resolved, BridgeError> {
        self.resolve(id).await
    }
    fn supports_admitted_resolution(&self) -> bool {
        false
    }
    /// Resolve only this retained entry; a replacement must never be spawned.
    async fn resolve_admitted_observed(
        &self,
        _entry: &std::sync::Arc<AgentEntry>,
        _observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<Resolved, BridgeError> {
        Err(BridgeError::ConfigMismatch {
            field: "fallback entry",
        })
    }
    /// Lease and read one exact immutable entry without spawning a backend. `None` is an explicit
    /// opt-out for registries that cannot provide the bound V2 contract.
    fn bind_entry_use(&self, _id: &crate::ids::AgentId) -> Option<BoundEntryUseV1> {
        None
    }
    /// Resolve the backend owned by the exact slot already captured in `bound`. The default
    /// refuses; it must never re-look-up by agent id.
    async fn resolve_bound(
        &self,
        _bound: &BoundEntryUseV1,
        _effect: &crate::execution_policy::BoundProviderEffectV1,
        _observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<std::sync::Arc<dyn AgentBackend>, BridgeError> {
        Err(BridgeError::BindUnsupported)
    }
    /// Resolve the default backend owned by the exact slot already captured in `bound`, without
    /// re-reading mutable registry state (Issue #212). Compatibility registries without bound
    /// slots fall back to `resolve_observed`.
    async fn resolve_bound_entry(
        &self,
        bound: &BoundEntryUseV1,
        observer: std::sync::Arc<dyn DiagnosticObserver>,
    ) -> Result<Resolved, BridgeError> {
        self.resolve_observed(&bound.entry.id, observer).await
    }
    /// Capture the billing snapshot paired with a live retained `lease` in one atomic registry
    /// state load. Returns `Err(BridgeError::SessionExpired)` if `lease` has been retired or
    /// replaced by a new slot generation; config-only reloads that retain the same slot succeed
    /// with the new billing mapping (Issue #212).
    fn billing_snapshot_for_lease(
        &self,
        _agent: &crate::ids::AgentId,
        lease: &dyn Lease,
    ) -> Result<Option<crate::accounting::BillingSnapshotV1>, BridgeError> {
        if lease.is_retired() {
            return Err(BridgeError::SessionExpired);
        }
        Ok(None)
    }
    /// Atomically read both the current entry and billing snapshot paired with a live retained
    /// `lease` from ONE immutable registry state load (Issue #212). Prevents config-only reload
    /// skew between `claim.entry` and `claim.billing`.
    fn entry_and_billing_for_lease(
        &self,
        agent: &crate::ids::AgentId,
        lease: &dyn Lease,
    ) -> Result<
        (
            Option<std::sync::Arc<AgentEntry>>,
            Option<crate::accounting::BillingSnapshotV1>,
        ),
        BridgeError,
    > {
        let billing = self.billing_snapshot_for_lease(agent, lease)?;
        Ok((self.entry_snapshot(agent), billing))
    }
    /// Retire ONLY the exact slot captured in `bound`, without touching a healthy replacement
    /// slot installed by a concurrent reload (Issue #212).
    async fn invalidate_bound_entry(&self, bound: &BoundEntryUseV1) {
        self.invalidate(&bound.entry.id).await;
    }
    /// Current billing snapshot from this registry, when backed by atomic registry snapshots.
    fn billing_snapshot(&self) -> Option<crate::accounting::BillingSnapshotV1> {
        None
    }
    /// Retire only the exact backend subslot selected by this bound use. Compatibility registries
    /// have no bound subslots and intentionally do nothing.
    async fn invalidate_bound(
        &self,
        _bound: &BoundEntryUseV1,
        _effect_digest: &crate::execution_policy::Sha256HexV1,
    ) {
    }
    /// Return the default agent id for this registry.
    fn default_id(&self) -> crate::ids::AgentId;
    /// Return the currently configured model/effort/mode without resolving or
    /// spawning a backend. Registries that cannot prove this shape return None;
    /// callers must mark the resulting workload fingerprint incomplete.
    fn configured_effective(
        &self,
        _id: &crate::ids::AgentId,
    ) -> Option<crate::domain::EffectiveConfig> {
        None
    }
    /// Atomically reconcile the registry to the given snapshot. [§4.5]
    async fn apply(&self, snapshot: RegistrySnapshot) -> Result<(), BridgeError>;
    /// Drop the cached backend for `agent` so the next `resolve` RESPAWNS a fresh process (E6 retry
    /// reset). Best-effort + idempotent; unknown agent ⇒ no-op. Default: no-op (non-spawning registries).
    async fn invalidate(&self, _agent: &crate::ids::AgentId) {}
    /// Return the current agent entry config without resolving or spawning a backend.
    /// Registries that cannot provide a non-spawning snapshot return `None`;
    /// workflow dispatcher preflight treats `None` as an explicit opt-out for
    /// that agent because it must not resolve/spawn merely to discover config.
    fn entry_snapshot(&self, _id: &crate::ids::AgentId) -> Option<std::sync::Arc<AgentEntry>> {
        None
    }
    /// List all registered agent ids.
    fn list(&self) -> Vec<crate::ids::AgentId>;
    /// Per-agent MCP server names, for agent-card advertisement (ADR-0028) — `(agent_id, [server
    /// names])` for each agent that has any `[[agents.mcp]]`. Read-only over the config (no spawn).
    /// Defaults to empty (test/mocked registries advertise nothing).
    fn mcp_advertisement(&self) -> Vec<(String, Vec<String>)> {
        Vec::new()
    }
}

#[async_trait::async_trait]
pub trait ConfigSource: Send + Sync {
    /// Load the current registry snapshot from the config source.
    async fn load(&self) -> Result<RegistrySnapshot, BridgeError>;
    /// Return a stream of snapshots that fires whenever the source changes.
    fn watch(&self) -> futures::stream::BoxStream<'static, RegistrySnapshot>;
}

#[async_trait::async_trait]
pub trait ConfigStore: ConfigSource {
    /// Upsert an agent entry (3b.2+ admin API write-back — defined now, impl'd later).
    async fn upsert(&self, entry: AgentEntry) -> Result<(), BridgeError>;
    /// Remove an agent entry by id.
    async fn remove(&self, id: &crate::ids::AgentId) -> Result<(), BridgeError>;
}

#[cfg(test)]
mod v25rt {
    use super::*;
    use crate::ids::AgentId;
    #[test]
    fn route_target_local() {
        let r = RouteTarget::Local(AgentId::parse("kiro").unwrap());
        assert!(matches!(r, RouteTarget::Local(a) if a.as_str() == "kiro"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::BridgeError;
    use futures::StreamExt;

    #[test]
    fn default_policy_engine_never_defers() {
        struct OldStyle;
        impl PolicyEngine for OldStyle {
            fn decide(
                &self,
                _: &PermissionRequest,
                _: &SessionContext,
            ) -> Result<PermissionDecision, BridgeError> {
                Ok(PermissionDecision::Approve)
            }
        }
        let out =
            OldStyle.interactive_decide(&PermissionRequest::with_id("r", false), &SessionContext);
        assert!(matches!(
            out,
            PolicyOutcome::Decide(Ok(PermissionDecision::Approve))
        ));
    }

    struct FakeStore {
        inner: std::sync::Mutex<std::collections::HashMap<String, String>>,
        pending: std::sync::Mutex<std::collections::HashMap<String, PendingRequest>>,
        peer_tasks: std::sync::Mutex<std::collections::HashMap<String, PeerTaskId>>,
        cancels: std::sync::Mutex<std::collections::HashSet<String>>,
        fanouts: std::sync::Mutex<std::collections::HashSet<String>>,
    }
    impl FakeStore {
        fn new() -> Self {
            Self {
                inner: Default::default(),
                pending: Default::default(),
                peer_tasks: Default::default(),
                cancels: Default::default(),
                fanouts: Default::default(),
            }
        }
    }
    #[async_trait::async_trait]
    impl SessionStore for FakeStore {
        async fn put(&self, t: &TaskId, s: &SessionId) -> Result<(), BridgeError> {
            self.inner
                .lock()
                .unwrap()
                .insert(t.as_str().into(), s.as_str().into());
            Ok(())
        }
        async fn session_for(&self, t: &TaskId) -> Result<Option<SessionId>, BridgeError> {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .get(t.as_str())
                .map(|s| SessionId::parse(s.clone()).unwrap()))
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
        async fn set_peer_task(&self, t: &TaskId, peer: &PeerTaskId) -> Result<(), BridgeError> {
            self.peer_tasks
                .lock()
                .unwrap()
                .insert(t.as_str().into(), peer.clone());
            Ok(())
        }
        async fn peer_task_for(&self, t: &TaskId) -> Result<Option<PeerTaskId>, BridgeError> {
            Ok(self.peer_tasks.lock().unwrap().get(t.as_str()).cloned())
        }
        async fn request_cancel(&self, t: &TaskId) -> Result<(), BridgeError> {
            self.cancels.lock().unwrap().insert(t.as_str().into());
            Ok(())
        }
        async fn cancel_requested(&self, t: &TaskId) -> Result<bool, BridgeError> {
            Ok(self.cancels.lock().unwrap().contains(t.as_str()))
        }
        async fn set_fanout(&self, t: &TaskId) -> Result<(), BridgeError> {
            self.fanouts.lock().unwrap().insert(t.as_str().into());
            Ok(())
        }
        async fn is_fanout(&self, t: &TaskId) -> Result<bool, BridgeError> {
            Ok(self.fanouts.lock().unwrap().contains(t.as_str()))
        }
    }

    struct FakeBackend;
    #[async_trait::async_trait]
    impl AgentBackend for FakeBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<Part>,
        ) -> Result<BackendStream, BridgeError> {
            let updates = vec![
                Ok(Update::Text("hi".into())),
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

    #[derive(Default)]
    struct CountingSink {
        records: std::sync::atomic::AtomicUsize,
    }

    impl CountingSink {
        fn count(&self) -> usize {
            self.records.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl RichEventSink for CountingSink {
        fn record(&self, _kind: crate::orch::OrchEventKind) {
            self.records
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        async fn flush(&self) -> Result<(), BridgeError> {
            Ok(())
        }
    }

    /// Exact released-shape compile regression: implements only `route`.
    struct AlwaysKiro;
    impl RouteDecision for AlwaysKiro {
        fn route(&self, _t: &TaskMeta) -> Result<RouteTarget, BridgeError> {
            Ok(RouteTarget::Local(AgentId::parse("kiro")?))
        }
    }

    #[tokio::test]
    async fn backend_streams_text_then_done() {
        let mut s = FakeBackend
            .prompt(&SessionId::parse("s").unwrap(), vec![])
            .await
            .unwrap();
        assert!(matches!(s.next().await, Some(Ok(Update::Text(t))) if t == "hi"));
        assert!(
            matches!(s.next().await, Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn")
        );
        assert!(s.next().await.is_none());
    }

    #[tokio::test]
    async fn prompt_observed_defaults_to_prompt() {
        let backend = FakeBackend;
        let sink = std::sync::Arc::new(CountingSink::default());
        let dyn_sink: std::sync::Arc<dyn RichEventSink> = sink.clone();

        let mut stream = backend
            .prompt_observed(&SessionId::parse("s").unwrap(), vec![], dyn_sink)
            .await
            .unwrap();

        assert!(matches!(
            stream.next().await,
            Some(Ok(Update::Text(text))) if text == "hi"
        ));
        assert!(matches!(
            stream.next().await,
            Some(Ok(Update::Done { stop_reason, .. })) if stop_reason == "end_turn"
        ));
        assert!(stream.next().await.is_none());
        assert_eq!(sink.count(), 0);
    }

    #[tokio::test]
    async fn store_put_and_session_for_roundtrip() {
        let st = FakeStore::new();
        let t = TaskId::parse("t-sess").unwrap();
        let s = SessionId::parse("s-abc").unwrap();
        st.put(&t, &s).await.unwrap();
        let found = st.session_for(&t).await.unwrap();
        assert_eq!(found.unwrap().as_str(), "s-abc");
    }

    #[tokio::test]
    async fn backend_cancel_returns_ok() {
        FakeBackend
            .cancel(&SessionId::parse("s").unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn store_pending_roundtrips_and_clears() {
        let st = FakeStore::new();
        let t = TaskId::parse("t").unwrap();
        st.put_pending(
            &t,
            &PendingRequest {
                request_id: "r1".into(),
                kind: PendingKind::Permission,
            },
        )
        .await
        .unwrap();
        assert_eq!(st.take_pending(&t).await.unwrap().unwrap().request_id, "r1");
        assert!(st.take_pending(&t).await.unwrap().is_none());
    }

    #[test]
    fn route_decision_is_sync_and_routes_to_kiro() {
        let r = AlwaysKiro.route(&TaskMeta::default()).unwrap();
        assert!(matches!(r, RouteTarget::Local(a) if a.as_str() == "kiro"));
    }

    #[test]
    fn domain_constructors_exist() {
        let _ = PermissionRequest::read();
        let _ = PermissionRequest::interactive();
        let _ = SessionContext::test();
        let _ = InboundRequest::anon();
        let _ = InboundRequest::with_token("tok");
    }

    #[tokio::test]
    async fn store_fanout_marker_roundtrips() {
        let st = FakeStore::new();
        let t = TaskId::parse("t-fanout").unwrap();
        assert!(!st.is_fanout(&t).await.unwrap());
        st.set_fanout(&t).await.unwrap();
        assert!(st.is_fanout(&t).await.unwrap());
        // Idempotent: setting again must not fail.
        st.set_fanout(&t).await.unwrap();
        assert!(st.is_fanout(&t).await.unwrap());
    }

    #[tokio::test]
    async fn agentbackend_defaults_are_noops_or_refusals_and_object_safe() {
        struct Fake;
        #[async_trait::async_trait]
        impl AgentBackend for Fake {
            async fn prompt(
                &self,
                _: &crate::ids::SessionId,
                _: Vec<crate::domain::Part>,
            ) -> Result<BackendStream, BridgeError> {
                unreachable!()
            }
            async fn cancel(&self, _: &crate::ids::SessionId) -> Result<(), BridgeError> {
                Ok(())
            }
        }
        let f = Fake;
        f.configure_session(
            &crate::ids::SessionId::parse("s").unwrap(),
            &crate::domain::SessionSpec::from_config(crate::domain::EffectiveConfig::default()),
        )
        .await
        .unwrap();
        let session = crate::ids::SessionId::parse("s").unwrap();
        assert_eq!(
            f.resource_flight_v1(),
            Err(BridgeError::ResourceFlightUnsupported)
        );
        assert_eq!(
            f.attach_resource_flight_owner_v1(&session),
            Err(BridgeError::ResourceFlightUnsupported)
        );
        f.forget_session(&crate::ids::SessionId::parse("s").unwrap())
            .await;
        f.release_session(&crate::ids::SessionId::parse("s").unwrap())
            .await;
        assert_eq!(
            f.reconcile_config(
                &crate::ids::SessionId::parse("s").unwrap(),
                &crate::domain::SessionSpec::from_config(Default::default()),
            )
            .await
            .unwrap(),
            crate::orch::ReconcileOutcome::NotAdvertised,
        );
        assert_eq!(f.capabilities(), crate::orch::AgentSessionCaps::default());
        // A backend that implements nothing about forking refuses it as an unsupported kind.
        let unsupported = crate::error::ForkRefusal::BackendUnsupported;
        assert_eq!(f.fork_support(), Err(unsupported));
        assert_eq!(
            f.fork_session(&session, &crate::ids::SessionId::parse("t").unwrap())
                .await,
            Err(BridgeError::ForkRefused {
                reason: unsupported
            })
        );
        f.retire().await.unwrap();
        let _obj: std::sync::Arc<dyn AgentBackend> = std::sync::Arc::new(Fake); // object-safe
    }

    #[test]
    fn cleanup_disposition_composition_is_closed_and_conservative() {
        use BackendCleanupDispositionV1::{Complete, Preserved, Retained, Unknown};

        for (outer, inner, expected) in [
            (Complete, Complete, Complete),
            (Complete, Retained, Retained),
            (Complete, Preserved, Preserved),
            (Complete, Unknown, Unknown),
            (Retained, Complete, Retained),
            (Retained, Retained, Retained),
            (Retained, Preserved, Preserved),
            (Retained, Unknown, Unknown),
            (Preserved, Complete, Preserved),
            (Preserved, Retained, Preserved),
            (Preserved, Preserved, Preserved),
            (Preserved, Unknown, Unknown),
            (Unknown, Complete, Unknown),
            (Unknown, Retained, Unknown),
            (Unknown, Preserved, Unknown),
            (Unknown, Unknown, Unknown),
        ] {
            assert_eq!(outer.combine(inner), expected);
        }
    }
}
