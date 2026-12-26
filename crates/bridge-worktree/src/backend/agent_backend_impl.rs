use super::*;

#[async_trait::async_trait]
impl AgentBackend for WorktreeBackend {
    async fn prompt(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        self.inner.prompt(session, parts).await
    }

    async fn prompt_observed(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        sink: Arc<dyn RichEventSink>,
    ) -> Result<BackendStream, BridgeError> {
        self.inner.prompt_observed(session, parts, sink).await
    }

    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        self.inner
            .prompt_with_observers(session, parts, observers)
            .await
    }

    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        self.inner.resource_flight_v1()
    }

    fn session_catalog(&self, session: &SessionId) -> Option<bridge_core::catalog::AgentCaps> {
        self.inner.session_catalog(session)
    }

    fn attach_resource_flight_owner_v1(
        &self,
        session: &SessionId,
    ) -> Result<BackendResourceFlightV1, BridgeError> {
        self.inner.attach_resource_flight_owner_v1(session)
    }

    fn transfer_cleanup_deadline_v1(
        &self,
        session: &SessionId,
        reason: BoundedRecoveryReasonV1,
    ) -> Result<CleanupDeadlineTransferV1, BridgeError> {
        self.inner.transfer_cleanup_deadline_v1(session, reason)
    }

    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
        self.inner.cancel(session).await
    }

    async fn cancel_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<(), BridgeError> {
        self.inner.cancel_observed(session, observer).await
    }

    async fn configure_turn(&self, session: &SessionId, meta: TurnMeta) {
        self.inner.configure_turn(session, meta).await;
    }

    async fn configure_turn_liveness(
        &self,
        session: &SessionId,
        liveness: bridge_core::turn_liveness::TurnLivenessRequestV1,
    ) {
        self.inner.configure_turn_liveness(session, liveness).await;
    }

    async fn configure_bound_session(
        &self,
        session: &SessionId,
        spec: &BoundSessionSpecV1,
    ) -> Result<(), BridgeError> {
        let admission = self.admit_configure(session)?;
        let frozen = spec.provider_effect.frozen();
        let session_cwd = spec
            .session
            .cwd
            .as_ref()
            .ok_or(BridgeError::ConfigMismatch {
                field: "bound session cwd",
            })?;
        if session_cwd != &frozen.effect.effective_session_cwd
            || session_cwd != frozen.checkout.effective_cwd()
        {
            return Err(BridgeError::ConfigMismatch {
                field: "bound session cwd",
            });
        }

        match &frozen.checkout {
            FrozenCheckoutEffectV1::Direct { .. } => {
                let mut admission = admission;
                let result = self.inner.configure_bound_session(session, spec).await;
                if result.is_ok() {
                    admission.retain_for_session();
                }
                result
            }
            FrozenCheckoutEffectV1::Worktree { .. } => {
                let resolved =
                    validate_bound_worktree(&self.cfg, &self.allowed_root, &frozen.checkout)?;
                self.configure_bound_resolved_with_admission(session, spec, resolved, admission)
                    .await
            }
        }
    }

    async fn configure_session(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<(), BridgeError> {
        let mut admission = self.admit_configure(session)?;
        let repo = match &spec.cwd {
            Some(c) => c.clone(),
            None => {
                let result = self.inner.configure_session(session, spec).await;
                if result.is_ok() {
                    admission.retain_for_session();
                }
                return result;
            }
        };

        if !self.provider.is_git_repo(repo.as_str()).await {
            let result = self.inner.configure_session(session, spec).await;
            if result.is_ok() {
                admission.retain_for_session();
            }
            return result;
        }

        let resolved = resolve_worktree(
            &self.cfg,
            &self.allowed_root,
            repo.as_str(),
            session.as_str(),
        )?;
        let key = session.as_str().to_string();
        let reservation_entry = WtEntry {
            canonical_source: resolved.canonical_source.clone(),
            worktree_path: resolved.worktree_path.clone(),
            // Legacy: a reservation precedes materialization, so no custody evidence exists yet.
            // The disk arm of the deletion gate still applies to this entry.
            custody: WtCustodyV1::Legacy,
            protection: None,
        };
        let admission_cell = admission.cell.clone();
        let claim;

        loop {
            let map_changed = self.notify.notified();
            let configure_changed = admission_cell.configure_settled.notified();
            let mut map = self.map.lock().await;
            match map.get(session.as_str()) {
                // R2f1b READY-REUSE POLICY (2b1 opus S-3), enforced by an explicit arm rather
                // than a wildcard: a checkout the custody machinery is retaining — because a
                // preservation claim awaits R2f2 disposition, or because the deletion gate refused
                // and this entry is its last owner — is NOT a cwd a new session may be handed. The
                // pre-2c1 `Ready` arm validated only `canonical_source`, so it would have
                // configured a session directly on top of preserved work and let the agent write
                // over it.
                //
                // V2 is byte-identical: a legacy checkout never enters this state (it is reached
                // only from a custody-positive gate refusal or the preservation barrier), and the
                // `Ready` arm below is unchanged for both regimes.
                Some(WtState::Retained { entry, retention }) => {
                    let reason = format!(
                        "worktree checkout {} is retained under R2f1b custody ({retention:?}) and \
                         cannot be reused as a session cwd",
                        entry.worktree_path
                    );
                    drop(map);
                    return Err(BridgeError::ConfigInvalid { reason });
                }
                Some(WtState::Ready(e)) => {
                    if e.canonical_source != resolved.canonical_source {
                        return Err(BridgeError::ConfigMismatch { field: "cwd" });
                    }
                    let worktree_path = e.worktree_path.clone();
                    drop(map);
                    let sub = SessionSpec {
                        config: spec.config.clone(),
                        cwd: Some(SessionCwd::parse(&worktree_path)?),
                    };
                    let result = self.inner.configure_session(session, &sub).await;
                    if result.is_ok() {
                        admission.retain_for_session();
                    }
                    return result;
                }
                Some(WtState::Reserving { configure, .. }) => {
                    let owner_active = admission_cell
                        .lifecycle
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .active_configures
                        .contains(configure);
                    drop(map);
                    if !owner_active {
                        // The reservation owner was canceled before publishing
                        // Ready. Give up our own admission so the cleanup flight
                        // can take the orphaned metadata without self-waiting.
                        admission.retain_failed_configure_cleanup();
                        drop(admission);
                        self.cleanup_session_with_sealed_admission(
                            session,
                            CleanupStrength::Release,
                            true,
                        )
                        .await?;
                        return Err(BridgeError::SessionExpired);
                    }
                    tokio::select! {
                        _ = map_changed => {}
                        _ = configure_changed => {}
                    }
                }
                None => {
                    if self.sealed.load(Ordering::SeqCst) {
                        return Err(BridgeError::SessionExpired);
                    }
                    admission.arm_cleanup_on_drop();
                    claim = self.next_claim.fetch_add(1, Ordering::Relaxed);
                    map.insert(
                        key.clone(),
                        WtState::Reserving {
                            claim,
                            configure: admission.id(),
                            entry: reservation_entry.clone(),
                        },
                    );
                    break;
                }
            }
        }

        let common_dir = match self
            .provider
            .add(&resolved.canonical_source, &resolved.worktree_path)
            .await
        {
            Ok(common_dir) => common_dir,
            Err(e) => {
                // Keep the reservation metadata until the shared cleanup cell
                // owns it. Provider add may have partially succeeded, so an
                // explicit retry must retain the exact source/path.
                admission.retain_failed_configure_cleanup();
                drop(admission);
                let _ = self
                    .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                    .await;
                return Err(e);
            }
        };

        let sidecar = WorktreeSidecar {
            canonical_source: resolved.canonical_source.clone(),
            common_dir,
            worktree_path: resolved.worktree_path.clone(),
            owner: self.cfg.owner.clone(),
            run_id: self.identity.run_id.clone(),
            host: self.identity.host.clone(),
            lease: self.identity.lease.clone(),
        };
        if let Err(e) = write_sidecar(&sidecar) {
            admission.retain_failed_configure_cleanup();
            drop(admission);
            let _ = self
                .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                .await;
            return Err(e);
        }

        let sub_cwd = match SessionCwd::parse(&resolved.worktree_path) {
            Ok(cwd) => cwd,
            Err(e) => {
                admission.retain_failed_configure_cleanup();
                drop(admission);
                let _ = self
                    .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                    .await;
                return Err(e);
            }
        };
        let sub = SessionSpec {
            config: spec.config.clone(),
            cwd: Some(sub_cwd),
        };
        if let Err(e) = self.inner.configure_session(session, &sub).await {
            admission.retain_failed_configure_cleanup();
            drop(admission);
            let _ = self
                .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                .await;
            return Err(e);
        }

        let mut map = self.map.lock().await;
        let owns_claim = matches!(
            map.get(session.as_str()),
            Some(WtState::Reserving { claim: current, .. }) if *current == claim
        );
        if owns_claim {
            let sealed = self.sealed.load(Ordering::SeqCst);
            map.insert(
                key,
                WtState::Ready(WtEntry {
                    canonical_source: resolved.canonical_source,
                    worktree_path: resolved.worktree_path,
                    custody: WtCustodyV1::Legacy,
                    protection: None,
                }),
            );
            self.notify.notify_waiters();
            drop(map);
            if sealed {
                // Per-session cleanup waits for admitted configuration. Give
                // up this admission before joining the cleanup flight to avoid
                // waiting on ourselves during retirement.
                admission.retain_failed_configure_cleanup();
                drop(admission);
                let _ = self
                    .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                    .await;
                return Err(BridgeError::SessionExpired);
            }
            admission.retain_for_session();
            return Ok(());
        }
        drop(map);
        admission.retain_failed_configure_cleanup();
        drop(admission);
        let _ = self
            .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
            .await;
        self.notify.notify_waiters();
        Err(BridgeError::SessionExpired)
    }

    async fn forget_session(&self, session: &SessionId) {
        let _ = self.cleanup_session(session, CleanupStrength::Forget).await;
    }

    async fn forget_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session(session, CleanupStrength::Forget).await
    }

    async fn forget_session_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session_observed(session, CleanupStrength::Forget, observer)
            .await
    }

    async fn release_session(&self, session: &SessionId) {
        let _ = self
            .cleanup_session(session, CleanupStrength::Release)
            .await;
    }

    async fn release_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session(session, CleanupStrength::Release)
            .await
    }

    async fn release_session_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session_observed(session, CleanupStrength::Release, observer)
            .await
    }

    /// §5.1 step 6's barrier, from the caller's side: preserve this session's checkout BEFORE the
    /// caller signals the session or its resources.
    ///
    /// This backend does NOT forward to `inner`. A checkout belongs to the worktree layer; an
    /// inner ACP/API/container backend owns none, so forwarding would only give a wrapped backend
    /// a chance to answer a question about an object it does not have.
    ///
    /// Three effects, in this order, and the order matters:
    ///
    /// 1. **The transitions run first** — `LiveProtected → PreservationPrepared →
    ///    Preserved | PreservationUnknown` — so the durable claim exists before the caller's next
    ///    line, which is the death signal.
    /// 2. **The session's checkout disposition is raised to `Preserve`**, monotonically, so every
    ///    later cleanup flight for this session serves preservation and no equal-strength reclaim
    ///    can join a preserve flight (or the reverse).
    /// 3. **A terminally-preserved `Ready` entry becomes `Retained`**, which is what stops
    ///    `configure_session` handing a checkout awaiting R2f2 disposition to the next session
    ///    (2b1 opus S-3).
    ///
    /// # RULING — context-free callers must NOT arm preservation (slice 2c1 review)
    ///
    /// `SessionManager` (its eleven direct `release_session` sites, `ExpiryClaim`'s three entry
    /// APIs, the idle reaper), `BindingGuard::Drop`, `ConfigureAdmission::Drop` and controller
    /// retire must **not** call this method, and none of them does. It was proposed that a manager
    /// should preserve before every cancel; that is refused, and the reason is mechanical rather
    /// than stylistic: those callers have no workflow outcome by construction — a reaper fires on
    /// idleness, a `Drop` on a dropped future — so an unconditional manager-side `Preserve` would
    /// terminalize the checkout of a perfectly healthy warm session that merely went quiet, and
    /// `Preserved` is R2f1b-terminal. Only an R2f2 disposition could undo it.
    ///
    /// What those callers get instead is the fail-closed gate: their teardown reaches
    /// `run_cleanup_flight`, the gate refuses on custody evidence, and the report says `Retained`.
    /// The checkout survives with no claim, and the workflow-level owner (2c2's post-loop mint)
    /// makes the actual disposition decision when it has the outcome to make it with. Losing the
    /// exact claim in that window is the accepted cost, and it is bounded by 2c2 landing.
    async fn preserve_checkout_v1(
        &self,
        session: &SessionId,
        reason: CheckoutPreservationReasonV1,
    ) -> CheckoutPreservationV1 {
        let reason = match reason {
            CheckoutPreservationReasonV1::NodeFailure => PreservationReasonV1::NodeFailure,
            CheckoutPreservationReasonV1::Cancellation => PreservationReasonV1::Cancellation,
        };
        let entry = match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(entry)) | Some(WtState::Retained { entry, .. }) => entry.clone(),
            Some(WtState::Reserving { entry, .. }) => entry.clone(),
            None => return CheckoutPreservationV1::NoCheckoutUnderCustody,
        };
        if entry.custody != WtCustodyV1::Protected {
            return CheckoutPreservationV1::NoCheckoutUnderCustody;
        }
        if self
            .raise_checkout_disposition(session, CheckoutDispositionV1::Preserve, Some(reason))
            .await
            .is_none()
        {
            return CheckoutPreservationV1::NoCheckoutUnderCustody;
        }
        // 3s linearization: the raise above queues at the deletion-admission guard, so an
        // in-flight capability mint completes before it returns — and (repair R1, both review
        // lenses) the mint holds that guard THROUGH its map projection, so this post-admission
        // re-read is exact in BOTH directions: absence means removal preceded the raise, and
        // presence means the checkout genuinely still exists (no removal can be mid-projection
        // while this writer holds admission, and no new mint can run once `Preserve` is raised).
        let entry = match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(entry)) | Some(WtState::Retained { entry, .. }) => entry.clone(),
            Some(WtState::Reserving { entry, .. }) => entry.clone(),
            None => return CheckoutPreservationV1::NoCheckoutUnderCustody,
        };
        if entry.custody != WtCustodyV1::Protected {
            return CheckoutPreservationV1::NoCheckoutUnderCustody;
        }
        let outcome = preserve_entry_checkout(&entry, reason).await;
        let retention = match &outcome {
            PreservationOutcomeV1::Preserved | PreservationOutcomeV1::AlreadyPreserved => {
                Some(CheckoutRetentionV1::Preserved)
            }
            PreservationOutcomeV1::PreservationUnknown(_)
            | PreservationOutcomeV1::AlreadyUnknown => {
                Some(CheckoutRetentionV1::PreservationUnknown)
            }
            // Repair RE-6: an ambiguous outcome is NOT a `PreservationUnknown` record. After an
            // ambiguous prepared publication the disk says `PreservationPrepared`, and repair RA
            // makes that resumable, so it must stay distinguishable from a terminal state.
            PreservationOutcomeV1::Ambiguous(_) => Some(CheckoutRetentionV1::PreservationAmbiguous),
            PreservationOutcomeV1::Refused(_) => None,
        };
        if let Some(retention) = retention {
            let mut map = self.map.lock().await;
            let promote = matches!(
                map.get(session.as_str()),
                Some(WtState::Ready(current)) if current.worktree_path == entry.worktree_path
            );
            if promote {
                map.insert(
                    session.as_str().to_owned(),
                    WtState::Retained { entry, retention },
                );
                self.notify.notify_waiters();
            }
        }
        match outcome {
            PreservationOutcomeV1::Preserved | PreservationOutcomeV1::AlreadyPreserved => {
                CheckoutPreservationV1::Preserved
            }
            PreservationOutcomeV1::PreservationUnknown(reason) => {
                CheckoutPreservationV1::Unknown(format!("{reason:?}"))
            }
            PreservationOutcomeV1::AlreadyUnknown => {
                CheckoutPreservationV1::Unknown("already preservation-unknown".to_string())
            }
            PreservationOutcomeV1::Ambiguous(detail) => CheckoutPreservationV1::Ambiguous(detail),
            PreservationOutcomeV1::Refused(detail) => CheckoutPreservationV1::Refused(detail),
        }
    }

    /// §5.1's workflow-level checkout disposition (slice 2c2) — the post-loop settlement, and the
    /// ONLY entry point in the workspace from which a `DeletionCapabilityV1` can be minted.
    ///
    /// # The V2 boundary is the first check, and it is load-bearing
    ///
    /// A non-custody entry returns `NoCheckoutUnderCustody` before any disposition is raised and
    /// before any flight is started, so a legacy checkout's teardown is byte-identical to
    /// pre-2c2: the executor may call this for every session it configured without knowing which
    /// ones are V3, and a V2 session gets no extra release, no extra probe, and no extra cleanup
    /// flight. The worktree layer is the only layer that knows, so it is the one that answers.
    ///
    /// # The two arms
    ///
    /// * **Not healthy** — exactly [`Self::preserve_checkout_v1`]'s behaviour, reached through the
    ///   same helper. This is what disposes of P6's gate-retained context-free deaths: a checkout
    ///   whose session a reaper or a `Drop` tore down mid-run is `Retained` with NO claim (2c1's
    ///   ruling), and this pass is where it finally gets one.
    /// * **Globally healthy** — raise the disposition to `DeleteAuthorized` (monotonically: a
    ///   checkout already at `Preserve` is NOT lowered, so a preserved sibling cannot be deleted by
    ///   a later healthy projection) and run one ordinary `Release` cleanup flight. The mint,
    ///   the capability, and its consumption all live inside that flight, so the capability never
    ///   escapes the function that creates it.
    ///
    /// Running the healthy arm through the cleanup flight rather than beside it is deliberate: it
    /// is what makes the removal single-flighted against every concurrent teardown of the same
    /// session, gives it 2c1's typed `CleanupReportV1`, and composes the map-entry lifecycle
    /// (`Retained` cleared exactly once) with a capability-driven removal.
    async fn settle_workflow_checkout_v1(
        &self,
        session: &SessionId,
        outcome: WorkflowCheckoutOutcomeV1,
    ) -> CheckoutSettlementV1 {
        let mapped = match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(entry))
            | Some(WtState::Retained { entry, .. })
            | Some(WtState::Reserving { entry, .. }) => entry.clone(),
            None => return CheckoutSettlementV1::NoCheckoutUnderCustody,
        };
        if mapped.custody != WtCustodyV1::Protected {
            return CheckoutSettlementV1::NoCheckoutUnderCustody;
        }
        let reason = match outcome {
            WorkflowCheckoutOutcomeV1::NotHealthy(reason) => {
                return match self.preserve_checkout_v1(session, reason).await {
                    CheckoutPreservationV1::Preserved => CheckoutSettlementV1::Preserved,
                    CheckoutPreservationV1::Unknown(_detail) => CheckoutSettlementV1::Preserved,
                    CheckoutPreservationV1::Ambiguous(detail) => {
                        CheckoutSettlementV1::Ambiguous(detail)
                    }
                    CheckoutPreservationV1::Refused(detail) => {
                        CheckoutSettlementV1::Refused(detail)
                    }
                    CheckoutPreservationV1::NoCheckoutUnderCustody => {
                        CheckoutSettlementV1::NoCheckoutUnderCustody
                    }
                };
            }
            WorkflowCheckoutOutcomeV1::GloballyHealthy => None,
        };
        if self
            .raise_checkout_disposition(session, CheckoutDispositionV1::DeleteAuthorized, reason)
            .await
            .is_none()
        {
            return CheckoutSettlementV1::Refused(
                "the worktree backend is retiring; the checkout stays protected".to_string(),
            );
        }
        let report = self
            .cleanup_session_reported(session, CleanupStrength::Release, false)
            .await;
        match report.checkout {
            CheckoutCleanupDispositionV1::Removed => CheckoutSettlementV1::Removed,
            CheckoutCleanupDispositionV1::RemovedRecordAmbiguous(detail) => {
                CheckoutSettlementV1::RemovedRecordAmbiguous(detail)
            }
            CheckoutCleanupDispositionV1::Preserved => CheckoutSettlementV1::Preserved,
            CheckoutCleanupDispositionV1::NotNeeded => CheckoutSettlementV1::NoCheckoutUnderCustody,
            CheckoutCleanupDispositionV1::Retained
            | CheckoutCleanupDispositionV1::RemovalFailed => {
                CheckoutSettlementV1::Retained(match &report.result {
                    Ok(_) => "the checkout was retained under R2f1b custody".to_string(),
                    Err(error) => format!("{error:?}"),
                })
            }
        }
    }

    async fn reconcile_config(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<ReconcileOutcome, BridgeError> {
        // DECISION (slice 2c1 review, opus S7): `WtState::Retained` deliberately gets NO arm here
        // and falls through the wildcard to "not mapped". Reconciliation only forwards model and
        // effort to a live inner session; it hands no checkout to anybody and performs no
        // filesystem work, so the reuse hazard `Retained` exists to stop is not present. Routing a
        // retained checkout's path into a reconcile would be strictly worse — it would name a
        // preserved cwd to a live session — and refusing outright would break reconciliation for a
        // session whose checkout is merely retained. Falling through reconciles against the
        // caller's own spec, which is correct for both.
        let mapped = match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(e)) => Some(e.worktree_path.clone()),
            _ => None,
        };
        match mapped {
            Some(wt) => {
                let sub = SessionSpec {
                    config: spec.config.clone(),
                    cwd: Some(SessionCwd::parse(&wt)?),
                };
                self.inner.reconcile_config(session, &sub).await
            }
            None => self.inner.reconcile_config(session, spec).await,
        }
    }

    fn capabilities(&self) -> AgentSessionCaps {
        self.inner.capabilities()
    }

    fn terminal_evidence_capability(&self) -> EvidenceCapability {
        self.inner.terminal_evidence_capability()
    }

    fn bridge_owned_acp_child_liveness(&self) -> AcpChildLiveness {
        self.inner.bridge_owned_acp_child_liveness()
    }

    async fn retire(&self) -> Result<(), BridgeError> {
        self.inner.resource_flight_v1()?;
        {
            // Linearize the admission boundary with configure publication and
            // successful-flight eviction. A configured session already owns a
            // retained cell, so no known owner can fall through the sealed
            // no-op path before retirement snapshots it.
            let _cells = self
                .cleanup_cells
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.sealed.store(true, Ordering::SeqCst);
        }

        loop {
            let settled = self.configure_settled.notified();
            if self.configure_inflight.load(Ordering::SeqCst) == 0 {
                break;
            }
            settled.await;
        }

        // No configure admission remains. A Ready entry is ordinary retirement
        // work; any remaining Reserving entry is an ownerless canceled
        // configure whose stored cleanup metadata is now safe to take over.
        let mut sessions: Vec<String> = self.map.lock().await.keys().cloned().collect();
        sessions.extend(
            self.cleanup_cells
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .keys()
                .cloned(),
        );
        sessions.extend(
            self.preparation_flights
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .keys()
                .cloned(),
        );
        sessions.sort();
        sessions.dedup();

        let mut first_error = None;
        for raw in sessions {
            #[cfg(test)]
            {
                if self
                    .cleanup_cells
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .contains_key(&raw)
                {
                    self.retirement_joined_cell_count
                        .fetch_add(1, Ordering::SeqCst);
                    self.retirement_joined_cell.notify_waiters();
                }
            }
            let Ok(session) = SessionId::parse(raw) else {
                if first_error.is_none() {
                    first_error = Some(BridgeError::InvalidStateTransition);
                }
                continue;
            };
            if let Err(error) = self
                .cleanup_session_with_sealed_admission(&session, CleanupStrength::Release, true)
                .await
            {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Err(error) = self.inner.retire().await {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
