use super::*;

// ── SDK connection handle ────────────────────────────────────────────────────
//
// The connection's event loop (`connect_with`) owns a single task that runs
// until the connection closes, so we cannot keep the loop "in line". Instead
// `connect`/`spawn` start the loop in a dedicated tokio task whose `main_fn`
// publishes a clone of the `ConnectionTo<Agent>` handle out through a oneshot,
// then parks until shutdown. All agent-bound requests go through that cloned
// `cx`. (Driving the loop via a command channel is the alternative; a shared
// `cx` is simpler and is what Tasks 2–6 build prompt/cancel on top of.)
pub(super) struct AcpConn {
    pub(super) cx: ConnectionTo<Agent>,
    /// Negotiated agent capabilities from `initialize`.
    pub(super) agent_capabilities: AgentCapabilities,
    /// Authentication methods the agent advertised (drives `authenticate`).
    pub(super) auth_methods: Vec<AuthMethod>,
    /// Held for the backend's lifetime: the event-loop task parks on the paired
    /// receiver, so dropping this (on backend drop) closes the connection and
    /// lets the loop task exit cleanly. Tasks 2+ may signal it explicitly to
    /// drive shutdown / terminate.
    pub(super) _shutdown: oneshot::Sender<()>,
    /// Per-turn chunk routing: agent session id → the `Sender` for the turn
    /// currently streaming on that session. Shared with the notification handler
    /// closure registered in `connect`. `prompt` registers a `Sender` here
    /// BEFORE sending `session/prompt` and removes it once the turn ends.
    pub(super) updates: UpdateRegistry,
    pub(super) terminal_tombstones: EvidenceTombstones,
    /// The prompt turns live on this connection.
    pub(super) live_turns: LiveTurns,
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
pub(super) struct AgentSession {
    /// The agent-minted session id, set exactly once by the `session/new` that
    /// `ensure_session` drives. `OnceCell` guarantees single init under races.
    pub(super) agent_id: OnceCell<AgentSessionId>,
    /// What else `session/new` returned for this bridge session, and whether
    /// release has unpublished it (see [`MintLedger`]).
    pub(super) minted: StdMutex<MintLedger>,
    /// Single-flight owner for initialization. The owner moves into a spawned
    /// task, so cancelling the caller that first requested a session cannot
    /// cancel an already-started `session/new`/configuration lifecycle and
    /// leave a durable `Started` without a terminal event.
    pub(super) init_lock: Arc<Mutex<()>>,
    /// The cwd string that was ACTUALLY passed to `session/new` when this session
    /// was minted. Set by the same shielded single-flight task as `agent_id`
    /// (so it is always set iff the session exists) and used by the immutability
    /// guard: if a later `configure_session` stashes a DIFFERENT cwd for an
    /// already-minted session, `ensure_session` returns `InvalidStateTransition`
    /// rather than silently re-using the old cwd. ACP §11A: a session's cwd is
    /// fixed at `session/new` time.
    pub(super) minted_cwd: OnceCell<String>,
    /// Cwd selected by the one active mint attempt. `init_lock` makes this
    /// single-valued; the initializer clears it on every exit, while successful
    /// minting transfers durable ownership to `minted_cwd`.
    pub(super) active_mint_cwd: StdMutex<Option<String>>,
    /// Per-session turn lock. Held for the duration of a prompt turn so turns on
    /// one agent session run strictly sequentially. `Arc<Mutex<()>>` (not a bare
    /// field) so `prompt` can take an OWNED guard (`lock_owned`) and move it into
    /// the driver task that holds it for the whole streamed turn.
    pub(super) turn_lock: Arc<Mutex<()>>,
    /// Serializes the `session/fork` requests that fork THIS session, so concurrent forks of one
    /// settled source queue behind each other instead of seeing each other's hold on `turn_lock` as
    /// an in-flight turn. Not held by turns: it never delays the source or any fork's own turns.
    pub(super) fork_serial: Arc<Mutex<()>>,
    /// Operation-scoped accepted-work evidence for the turn that owns
    /// `turn_lock`. Routing ends as soon as the SDK result is terminal, but
    /// completion observation can still be in flight; this slot deliberately
    /// outlives the routing entry and is cleared before the turn lock releases.
    pub(super) turn_accepted: Arc<StdMutex<Option<Arc<AtomicBool>>>>,
    /// The advertised config surface from `session/new`, refreshed by later
    /// `session/set_config_option` calls so warm config reconcile can reuse it.
    pub(super) config_surface: StdMutex<Option<ConfigSurface>>,
    /// Cancel latch: set by `request_cancel` when a cancel arrives before the
    /// agent session exists, so the minting task can fire `session/cancel` as
    /// soon as the id is known.
    pub(super) cancel_requested: AtomicBool,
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
    pub(super) turn_kill: Arc<StdMutex<Option<Arc<tokio::sync::Notify>>>>,
}

/// Which agent sessions one bridge session minted beyond its published
/// `agent_id`, and who closes them. A single lock orders a mint publishing or
/// abandoning its id against release collecting the entry's ids, so each
/// minted id has exactly one closer. The same lock orders a turn starting
/// against release beginning (see [`AgentSession::admit_turn`]).
#[derive(Default)]
pub(super) struct MintLedger {
    /// Set by the release that unpublishes the entry, under the same hold of
    /// the session map as the removal and before that release's cancel goes
    /// out. A released entry never gains an `agent_id`, starts no further
    /// mint, and admits no further turn: whatever `session/new` returns for
    /// it is only closed.
    pub(super) released: bool,
    /// Ids a `session/new` returned that never became `agent_id` and that
    /// nobody has collected yet: a mint whose mode/model/effort setup fails
    /// abandons its agent-side session, and the retry mints another.
    pub(super) abandoned: Vec<AgentSessionId>,
    /// Left by release's close flight once it has collected the ids above.
    /// An id abandoned after that, by a mint the flight did not or could not
    /// wait for, is closed through this instead of being collected.
    pub(super) late_closer: Option<SessionCloser>,
}

impl AgentSession {
    pub(super) fn new() -> Self {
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

    pub(super) fn minted(&self) -> std::sync::MutexGuard<'_, MintLedger> {
        self.minted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record that release is taking this entry out of the session map.
    pub(super) fn mark_released(&self) {
        self.minted().released = true;
    }

    /// Whether release has unpublished this entry. A caller still holding it
    /// must neither mint for it nor reuse what was minted for it.
    pub(super) fn is_released(&self) -> bool {
        self.minted().released
    }

    /// Run `start`, which puts a turn on the wire for this entry's agent
    /// session, unless release has unpublished the entry. The ledger lock is
    /// held throughout, so `start` and [`Self::mark_released`] cannot
    /// interleave: a turn is either on the wire before the release that
    /// cancels it begins, or it never starts.
    pub(super) fn admit_turn<T>(&self, start: impl FnOnce() -> T) -> Option<T> {
        let minted = self.minted();
        (!minted.released).then(start)
    }

    /// Publish the id a mint settled on, with the cwd it was minted for.
    /// Refused once release has unpublished the entry: the id then stays with
    /// the mint's [`AbandonedMintGuard`] and is closed, never used.
    pub(super) fn publish_minted(
        &self,
        agent_id: AgentSessionId,
        cwd: String,
    ) -> Result<(), BridgeError> {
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
    pub(super) fn abandon_minted(&self, agent_id: AgentSessionId) {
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
    pub(super) fn take_abandoned(&self) -> Vec<AgentSessionId> {
        std::mem::take(&mut self.minted().abandoned)
    }

    /// Give release's close flight what is left for it to close: the ids
    /// abandoned since [`Self::take_abandoned`], and the published one. They
    /// come apart because only the published id can have carried a turn.
    /// `closer` stays behind for whatever a mint abandons after this.
    pub(super) fn hand_over_minted(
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
pub(super) struct ForkMint {
    pub(super) deadline: tokio::time::Instant,
    pub(super) source_id: AgentSessionId,
    pub(super) source_turn: OwnedMutexGuard<()>,
    pub(super) serial: OwnedMutexGuard<()>,
}

pub(super) struct ActiveMintCwdGuard(pub(super) Arc<AgentSession>);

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
pub(super) struct AbandonedMintGuard {
    pub(super) entry: Arc<AgentSession>,
    pub(super) agent_id: Option<AgentSessionId>,
}

impl AbandonedMintGuard {
    pub(super) fn arm(entry: Arc<AgentSession>, agent_id: AgentSessionId) -> Self {
        Self {
            entry,
            agent_id: Some(agent_id),
        }
    }

    pub(super) fn published(&mut self) {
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
pub(super) type PendingClose =
    Result<(SentRequest<CloseSessionResponse>, tokio::time::Instant), AcpTraceEvent>;

/// How many closes a [`SessionCloser`] sends, or settles, before it yields to
/// the runtime. An entry's backlog of abandoned ids has no bound of its own,
/// and the release caller's deadline can only fire between polls of the
/// flight.
pub(super) const CLOSE_BATCH: usize = 32;

/// What sending `session/close` needs from the backend, cloned out of it so
/// that a close can outlive the release call that asked for it.
///
/// Close ownership: from the moment release takes an entry out of the session
/// map, every agent session id that `session/new` returned for it is owed one
/// `session/close`. Two things end that: the close going on the wire, or the
/// connection being fenced, when the adapter is being torn down and takes the
/// session with it. Elapsed time never does.
#[derive(Clone)]
pub(super) struct SessionCloser {
    pub(super) cx: ConnectionTo<Agent>,
    pub(super) dispatch_gate: Arc<StdMutex<()>>,
    pub(super) unavailable: Arc<AtomicBool>,
    /// [`AcpConfig::cancel_grace`]: how long the answer to a close is awaited,
    /// counted from when that close was sent.
    pub(super) grace: Duration,
    pub(super) owner_key_fingerprint: i64,
    /// Pause taken before each request, to walk dispatch past the release
    /// caller's deadline.
    #[cfg(test)]
    pub(super) dispatch_delay: Option<Duration>,
    /// How many closes this closer and its clones have put on the wire, for
    /// a test to sample while a flight is still dispatching.
    #[cfg(test)]
    pub(super) sent: Arc<std::sync::atomic::AtomicUsize>,
}

impl SessionCloser {
    /// The outcome a flight records for a mint that outlived its deadline. It
    /// stands for an id that is not known yet, which makes it the only
    /// outcome that can be unsent on a usable connection.
    pub(super) fn mint_outlived_deadline(&self) -> AcpTraceEvent {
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
    pub(super) async fn close_released(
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
    pub(super) async fn fly_released(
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
    pub(super) fn close_late(self, agent_id: AgentSessionId) {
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
    pub(super) async fn dispatch(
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
    pub(super) fn send(&self, agent_id: AgentSessionId) -> PendingClose {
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
    pub(super) async fn settle(&self, pending: Vec<PendingClose>) -> Vec<AcpTraceEvent> {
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

pub(super) struct MintProcessEvidenceGuard {
    pub(super) stderr_ring: Option<ProcessStderrRing>,
    pub(super) credential_delivery_uncertain: bool,
}

impl MintProcessEvidenceGuard {
    pub(super) fn new(stderr_ring: Option<ProcessStderrRing>) -> Self {
        Self {
            stderr_ring,
            credential_delivery_uncertain: false,
        }
    }

    pub(super) fn arm(&mut self) {
        self.credential_delivery_uncertain = true;
    }

    pub(super) fn commit(&mut self) {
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

pub(super) struct TurnAcceptanceGuard {
    pub(super) slot: Arc<StdMutex<Option<Arc<AtomicBool>>>>,
    pub(super) accepted: Arc<AtomicBool>,
}

impl TurnAcceptanceGuard {
    pub(super) fn install(
        slot: Arc<StdMutex<Option<Arc<AtomicBool>>>>,
        accepted: Arc<AtomicBool>,
    ) -> Self {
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
pub(super) struct ConfigSurface {
    pub(super) opts: Vec<SessionConfigOption>,
    pub(super) models: Option<SessionModelState>,
    /// True when `session/set_config_option` returned an empty refreshed list after
    /// `ModelDecision::Apply`, so `opts` fell back to the pre-change `opts0` and
    /// `current_model` cannot be attributed truthfully to the applied model.
    pub(super) model_unconfirmed: bool,
}

impl ConfigSurface {
    pub(super) fn new(opts: Vec<SessionConfigOption>, models: Option<SessionModelState>) -> Self {
        Self {
            opts,
            models,
            model_unconfirmed: false,
        }
    }

    pub(super) fn with_model_unconfirmed(mut self, model_unconfirmed: bool) -> Self {
        self.model_unconfirmed = model_unconfirmed;
        self
    }

    pub(super) fn supports_effort_model_ids(&self) -> bool {
        self.models
            .as_ref()
            .is_some_and(SessionModelState::supports_effort_suffix)
    }
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(super) enum ApplyPurpose {
    Mint,
    Warm,
}

pub(super) enum ApplyConfigError {
    NotAdvertised(BridgeError),
    Rejected(BridgeError),
}

#[derive(Debug)]
pub(super) struct TeardownFailure {
    pub(super) error: BridgeError,
    pub(super) prompt_may_have_been_accepted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CancelDispatch {
    Delivered,
    Latched,
}

#[derive(Clone)]
pub(super) struct SessionConfigSnapshot {
    pub(super) desired_cwd: String,
    pub(super) config: EffectiveConfig,
    /// `None` is the V1 static-config fallback. `Some`, including an empty vector, is an exact
    /// already-rendered V2 delivery and must never consult `AcpConfig.mcp`.
    pub(super) bound_mcp: Option<Vec<McpServerSpec>>,
}

#[derive(Clone)]
pub(super) struct SessionConfigStash {
    pub(super) spec: SessionSpec,
    pub(super) bound_mcp: Option<Vec<McpServerSpec>>,
}
