use super::*;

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
pub(super) type UpdateSender = mpsc::UnboundedSender<TurnEvent>;
pub(super) type UpdateRegistry = Arc<StdMutex<HashMap<AgentSessionId, TurnRoute>>>;
pub(super) type EvidenceTombstoneKey = (AgentSessionId, String);
pub(super) type EvidenceTombstones =
    Arc<StdMutex<HashMap<EvidenceTombstoneKey, EvidenceTombstone>>>;

#[derive(Clone)]
pub(super) struct EvidenceTombstone {
    pub(super) binding: TurnEvidenceBinding,
    pub(super) sink: Arc<dyn TerminalEvidenceSink>,
}

pub(super) const MAX_EVIDENCE_TOMBSTONES: usize = 64;

pub(super) fn install_terminal_tombstone(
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

pub(super) fn matching_terminal_tombstone(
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

pub(super) struct TurnRoute {
    pub(super) tx: UpdateSender,
    pub(super) watch: Arc<TurnWatch>,
    // Task 6 consumes this from the reverse permission handler; Task 5 only
    // threads it onto the live route.
    #[allow(dead_code)]
    pub(super) turn_meta: Option<TurnMeta>,
    pub(super) cancelled: Arc<AtomicBool>,
    /// True only while the accepted agent turn can still require escalation.
    /// The terminal driver and cancel watcher race on this bit so a slow
    /// post-response observer cannot be mistaken for live agent work.
    pub(super) active: Arc<AtomicBool>,
    pub(super) prefix_attestation: Option<PrefixTurnState>,
    pub(super) activity: Arc<TurnProgress>,
    pub(super) terminal_evidence: Option<Arc<dyn TerminalEvidenceSink>>,
}

/// The prompt turns live on one connection. A turn counts from before its route is admitted
/// until its driver, once the turn has ended, has observed the agent process; a turn refused
/// before its prompt is installed stops counting when it is refused. A liveness escalation
/// that would cut other turns short waits on it before terminating the shared process.
#[derive(Clone)]
pub(super) struct LiveTurns(Arc<watch::Sender<usize>>);

impl Default for LiveTurns {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(0)))
    }
}

impl LiveTurns {
    pub(super) fn enter(&self) -> LiveTurn {
        self.0.send_modify(|count| *count += 1);
        LiveTurn(Arc::clone(&self.0))
    }

    pub(super) fn count(&self) -> usize {
        *self.0.borrow()
    }

    /// Resolves once no turn is live.
    pub(super) async fn drained(&self) {
        let _ = self.0.subscribe().wait_for(|count| *count == 0).await;
    }
}

/// One turn's count in [`LiveTurns`], released on drop.
pub(super) struct LiveTurn(Arc<watch::Sender<usize>>);

impl Drop for LiveTurn {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

pub(super) struct TurnProgress {
    pub(super) recorder: Arc<dyn AttemptRecorder>,
    pub(super) message_advance: AtomicU64,
    pub(super) thought_advance: AtomicU64,
    pub(super) usage_components: StdMutex<[u64; 8]>,
    pub(super) tool_transitions: AtomicU64,
    pub(super) tool_states: StdMutex<HashMap<String, String>>,
}

impl TurnProgress {
    pub(super) fn new(recorder: Arc<dyn AttemptRecorder>) -> Self {
        Self {
            recorder,
            message_advance: AtomicU64::new(0),
            thought_advance: AtomicU64::new(0),
            usage_components: StdMutex::new([0; 8]),
            tool_transitions: AtomicU64::new(0),
            tool_states: StdMutex::new(HashMap::new()),
        }
    }

    pub(super) fn add(
        &self,
        slot: &AtomicU64,
        phase: AttemptPhase,
        reason: ActivityReason,
        amount: u64,
    ) {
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

    pub(super) fn message(&self, amount: usize) {
        self.add(
            &self.message_advance,
            AttemptPhase::Provider,
            ActivityReason::MessageDelta,
            u64::try_from(amount).unwrap_or(u64::MAX),
        );
    }

    pub(super) fn thought(&self, amount: usize) {
        self.add(
            &self.thought_advance,
            AttemptPhase::Provider,
            ActivityReason::ThoughtDelta,
            u64::try_from(amount).unwrap_or(u64::MAX),
        );
    }

    pub(super) fn usage(&self, usage: &bridge_core::orch::UsageSnapshot) {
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

    pub(super) fn tool_transition(&self, kind: &OrchEventKind) {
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

pub(super) const OWNED_CHILD_OUTPUT_SAMPLE_INTERVAL: Duration = Duration::from_millis(25);

pub(super) fn record_owned_child_output(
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

pub(super) fn spawn_owned_child_output_sampler(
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
pub(super) struct PrefixTurnState {
    pub(super) producer_id: String,
    pub(super) turn_id: String,
    pub(super) marker_nonce_hex: String,
    pub(super) capability: PrefixAttestationCapability,
    pub(super) observed: Arc<StdMutex<Option<PrefixAttestationStatus>>>,
    pub(super) notify: Arc<Notify>,
    /// Set once the turn's control channel is drained: the driver unregisters
    /// the update route (under the registry lock, atomically with the last
    /// possible `record_control`) and then closes this flag. After the close,
    /// no control frame for the turn can be recorded, so a missing-control
    /// classification is causal, not clock-based.
    pub(super) control_closed: Arc<AtomicBool>,
}

/// Operational liveness backstop for callers that demand a terminal status
/// without having drained the control channel first (the production driver
/// always closes the drain before classifying, so it never waits here). The
/// bound's expiry is an operational failure and must NOT be audited as a
/// backend protocol violation: a valid in-flight frame could still arrive.
pub(super) const PREFIX_CONTROL_DRAIN_BACKSTOP: Duration = Duration::from_millis(250);

impl PrefixTurnState {
    pub(super) fn new(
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

    pub(super) fn record_control(&self, status: PrefixAttestationStatus) {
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

    pub(super) fn observed_status(&self) -> Option<PrefixAttestationStatus> {
        self.observed
            .lock()
            .ok()
            .and_then(|observed| observed.clone())
    }

    /// Close the turn's control channel. Call only after the update route was
    /// removed from the registry: route removal and `record_control` are
    /// serialized on the registry lock, so once the route is gone no further
    /// frame can be recorded and the observed state is final.
    pub(super) fn close_control(&self) {
        self.control_closed.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub(super) fn control_drained(&self) -> bool {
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
    pub(super) async fn terminal_status_after_control_quiescence(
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

    pub(super) fn terminal_status(&self, requested: bool) -> PrefixAttestationStatus {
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
pub(super) fn prefix_turn_state_for_meta(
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
pub(super) struct TurnWatch {
    pub(super) turn_start: tokio::time::Instant,
    /// Legacy watchdog anchor: `elapsed_ms + 1` of the last notification or permission request,
    /// `0` for none. Every frame bumps it, whatever it carries.
    pub(super) last_activity_ms: AtomicU64,
    pub(super) liveness: StdMutex<TurnLivenessTracker>,
    /// Raised on every paused→unpaused transition, so the timer recomputes the silence deadline
    /// it could not know while the clock was paused.
    pub(super) unpaused: Notify,
}

pub(super) fn bump_activity(w: &TurnWatch) {
    w.last_activity_ms.store(
        w.turn_start.elapsed().as_millis() as u64 + 1,
        Ordering::Relaxed,
    );
}

/// Map an ACP tool call status for the tracker; a status it does not know changes nothing.
pub(super) fn liveness_tool_phase(status: &ToolCallStatus) -> Option<ToolCallPhaseV1> {
    match status {
        ToolCallStatus::Pending => Some(ToolCallPhaseV1::Pending),
        ToolCallStatus::InProgress => Some(ToolCallPhaseV1::InProgress),
        ToolCallStatus::Completed => Some(ToolCallPhaseV1::Completed),
        ToolCallStatus::Failed => Some(ToolCallPhaseV1::Failed),
        _ => None,
    }
}

impl TurnWatch {
    pub(super) fn new(resolved: ResolvedTurnLivenessV1) -> Self {
        Self {
            turn_start: tokio::time::Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            liveness: StdMutex::new(TurnLivenessTracker::new(resolved)),
            unpaused: Notify::new(),
        }
    }

    pub(super) fn resolved(&self) -> ResolvedTurnLivenessV1 {
        self.tracker().resolved()
    }

    pub(super) fn tracker(&self) -> std::sync::MutexGuard<'_, TurnLivenessTracker> {
        self.liveness
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.turn_start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(super) fn apply(&self, transition: TurnLivenessTransitionV1) {
        if transition.unpaused {
            self.unpaused.notify_one();
        }
        if transition.overflowed {
            AcpTraceEvent::LivenessToolSetOverflow.emit();
        }
    }

    /// Classify one `session/update` by its typed variant. Every variant is activity, except a
    /// usage update whose totals equal the previous usage update's.
    pub(super) fn observe_update(&self, update: &SessionUpdate) {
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
    pub(super) fn permission_arrived(self: &Arc<Self>) -> PendingPermissionGuard {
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

    pub(super) fn legacy_deadline(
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

    pub(super) fn legacy_due(&self, watchdog: &bridge_core::domain::WatchdogConfig) -> bool {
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
    pub(super) fn liveness_deadline(&self) -> Option<tokio::time::Instant> {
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
    pub(super) fn due_cause(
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
pub(super) struct TurnBoardProbe {
    pub(super) watch: Arc<TurnWatch>,
    pub(super) agent: String,
}

impl TurnLivenessProbeV1 for TurnBoardProbe {
    fn snapshot(&self) -> TurnLivenessSnapshotV1 {
        let tracker = self.watch.tracker();
        tracker.snapshot(self.watch.elapsed_ms(), &self.agent)
    }
}

/// Holds one pending permission on its turn's clock. Moved into the task that resolves the
/// request, so it is released on every path: an answer, a timeout, a cancel or a drop.
pub(super) struct PendingPermissionGuard {
    pub(super) watch: Arc<TurnWatch>,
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
pub(super) fn spawn_turn_liveness_timer(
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
pub(super) enum TurnEvent {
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

pub(super) enum PromptDriverFailure {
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
pub(super) enum PromptDriverInterrupt {
    Liveness(TurnLivenessCauseV1),
    KillSwitch,
    ConsumerClosed,
}

pub(super) enum CancelSettle<T, E> {
    Prompt(Result<T, E>),
    KillSwitch,
    GraceElapsed,
}

pub(super) async fn settle_prompt_after_cancel<F, T, E>(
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
pub(super) type PendingStartRecords =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BridgeError>> + Send>>;

/// Takes over the records of a turn's stream start that were still pending when the turn
/// reported its failure without them, and records the turn's terminal transition, if it has
/// one, only after they succeed. The observer therefore accepts the turn's transitions in the
/// order the driver records them when it can wait, or a prefix of it, never out of order. The
/// flight is bounded by `DETACHED_START_RECORDS_BOUND`, after which it is dropped (cancelling
/// the observer's pending `record`). Each outcome is a typed trace event.
pub(super) fn spawn_detached_start_records(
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
