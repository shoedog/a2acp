use super::*;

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
    pub(super) async fn prompt_inner(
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
