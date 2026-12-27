use super::*;

pub(super) struct FailedColdLease {
    pub(super) _lease: Arc<dyn Lease>,
}
impl Lease for FailedColdLease {
    fn is_retired(&self) -> bool {
        true
    }
}

impl ColdTurnClaim {
    pub(super) fn validate(&self) -> Result<(), BridgeError> {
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

    pub(super) fn start_cleanup(
        &self,
    ) -> tokio::task::JoinHandle<Result<bridge_core::ports::BackendCleanupDispositionV1, BridgeError>>
    {
        self.start_cleanup_with(false)
    }

    pub(super) fn start_cleanup_with(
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

    pub(super) async fn cleanup(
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

pub(super) async fn governed_local_dispatch(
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
pub(super) struct PendingCold {
    pub(super) backend: Arc<dyn AgentBackend>,
    pub(super) lease: Arc<dyn Lease>,
    pub(super) session: SessionId,
    pub(super) abort: tokio_util::sync::CancellationToken,
}

pub(super) struct PendingColdGuard {
    pub(super) pending: Arc<std::sync::Mutex<HashMap<TaskId, PendingCold>>>,
    pub(super) task: TaskId,
    pub(super) session: SessionId,
}

impl PendingColdGuard {
    pub(super) fn is_current(&self) -> bool {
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
pub(super) async fn resolve_configure_bind(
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

pub(super) fn mint_cold_session() -> Result<SessionId, BridgeError> {
    SessionId::parse(format!("cold-{}", mint_turn_id()?.as_str()))
}

pub(super) fn mint_turn_id() -> Result<bridge_core::ids::TurnId, BridgeError> {
    generate_turn_id()
}

pub(super) fn effort_to_string(effort: bridge_core::domain::Effort) -> String {
    match effort {
        bridge_core::domain::Effort::Minimal => "minimal".to_string(),
        bridge_core::domain::Effort::Low => "low".to_string(),
        bridge_core::domain::Effort::Medium => "medium".to_string(),
        bridge_core::domain::Effort::High => "high".to_string(),
        bridge_core::domain::Effort::Xhigh => "xhigh".to_string(),
        bridge_core::domain::Effort::Max => "max".to_string(),
    }
}

pub(super) fn routed_session_context_id(routed: &RoutedCall) -> ContextId {
    routed
        .context_id
        .clone()
        .unwrap_or_else(|| ContextId::parse(routed.task.as_str()).expect("task id is non-empty"))
}

pub(super) fn obs_ctx_for_dispatch(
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

pub(super) fn obs_ctx_for_dispatch_with_turn_id(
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
pub(super) async fn warm_local_dispatch(
    srv: &Arc<InboundServer>,
    agent_id: &AgentId,
    routed: &RoutedCall,
    observer: Arc<dyn DiagnosticObserver>,
) -> Option<Result<LocalDispatch, BridgeError>> {
    warm_local_dispatch_bound(srv, agent_id, routed, observer, None, None).await
}

pub(super) async fn warm_local_dispatch_bound(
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
pub(super) async fn warm_local_dispatch_with_turn_id_minter<F>(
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

pub(super) async fn warm_local_dispatch_prepared<F>(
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
pub(super) async fn warm_local_dispatch_prepared_bound<F>(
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
pub(super) struct WarmWorkflowNodeDispatcher {
    pub(super) sm: Arc<crate::session_manager::SessionManager>,
    pub(super) parent: ContextId,
    pub(super) cwd: Option<SessionCwd>,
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
pub(super) struct WarmNodeCleanup {
    pub(super) guard: WarmCompletionGuard,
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
    pub(super) async fn finish(mut self: Box<Self>, exit: NodeTurnExit) -> Result<(), BridgeError> {
        self.arm_exit(&exit);
        let WarmNodeCleanup { guard } = *self;
        guard.complete().await.map(|_| ())
    }
}
