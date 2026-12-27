use super::*;

/// Exactly one pre-effect publisher owns a preparation flight. The phase is intentionally
/// sticky: a failed transfer publication remains transfer-owned debt rather than allowing a
/// barrier writer to race in and claim a different terminal outcome.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreparationPublicationPhaseV1 {
    Preparing = 0,
    TransferPublishing = 1,
    BarrierPublishing = 2,
    FailurePublishing = 3,
}

impl PreparationPublicationPhaseV1 {
    pub(super) const fn as_u8(self) -> u8 {
        self as u8
    }

    pub(super) fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Preparing,
            1 => Self::TransferPublishing,
            2 => Self::BarrierPublishing,
            3 => Self::FailurePublishing,
            _ => unreachable!("preparation publication phase is initialized from this enum"),
        }
    }
}

/// The pre-barrier blocking population is intentionally closed. A future slice may add a
/// blocking operation only by giving it a durable name here and placing a one-sample observation
/// on both sides of that operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreparationOperationV1 {
    JournalOpenPublish,
    CustodyEntryPublish,
    IdentityCapture,
}

impl PreparationOperationV1 {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::JournalOpenPublish => "journal_open_publish_sync",
            Self::CustodyEntryPublish => "custody_entry_publish_sync",
            Self::IdentityCapture => "identity_capture_sync",
        }
    }
}

/// An unarmed production flight cannot expire. Slice 4 will own production construction of this
/// carrier; this slice only permits the test seam to inject one.
#[derive(Clone, Debug)]
pub(super) struct PreparationBoundV1 {
    pub(super) clock: PreparationClockV1,
}

impl PreparationBoundV1 {
    pub(super) fn expired_reason(
        &self,
        operation: PreparationOperationV1,
    ) -> Option<BoundedPreparationTransferReasonV1> {
        let elapsed_ms = self.clock.elapsed_ms();
        if elapsed_ms < PREPARATION_ACTION_BOUND_MS {
            return None;
        }
        BoundedPreparationTransferReasonV1::new(format!(
            "preparation action bound exceeded before prepared barrier: operation={}, \
             action_bound_ms={}, control_bound_ms={}, observed_elapsed_ms={elapsed_ms}",
            operation.as_str(),
            PREPARATION_ACTION_BOUND_MS,
            PREPARATION_CONTROL_BOUND_MS,
        ))
        .ok()
    }
}
#[derive(Clone)]
pub struct WorktreeIdentity {
    pub run_id: String,
    pub host: String,
    pub lease: String,
}

pub(super) enum WtState {
    Reserving {
        claim: u64,
        configure: u64,
        entry: WtEntry,
    },
    Ready(WtEntry),
    /// The checkout is RETAINED under R2f1b custody: a cleanup refused to remove it, or the
    /// preservation barrier settled a terminal claim over it. This state exists for two reasons,
    /// both of them ledger obligations 2b1 deferred here (slice 2c1).
    ///
    /// **Ownership retention through refusal (2b1 sol-2 / D-2).** `entry_for_cleanup` POPS a
    /// `Reserving` entry before the gate runs, so a refused rollback used to lose its last
    /// in-memory owner while the checkout persisted: the cleanup cell is then evicted by the
    /// reporter (a refusal reports `Ok`), `state.entry` dies with it, and a later cleanup finds
    /// nothing to remove — ever. Re-inserting here keeps exactly one owner, so once protection
    /// lifts the next cleanup reaches exactly one provider removal.
    ///
    /// **Ready-means-reusable (2b1 opus S-3).** Re-inserting a refused reservation as `Ready` was
    /// explicitly rejected in 2b1 because `configure_session`'s `Ready` arm hands the checkout to
    /// the next session after validating only `canonical_source` — which would hand a checkout
    /// awaiting R2f2 disposition to a new session and let it write over preserved work. `Retained`
    /// is not reusable, and both configure entry points refuse it by name.
    Retained {
        entry: WtEntry,
        retention: CheckoutRetentionV1,
    },
}

/// Why a checkout is retained rather than removed. Reported, not collapsed to a bool, because a
/// live-but-protected checkout and a terminally-preserved one have different R2f1b futures: the
/// first is released by 2c2's deletion authority on a healthy workflow outcome, the second only by
/// an R2f2 disposition.
///
/// `Ord` is the "keep the strongest knowledge" rule used by [`WorktreeBackend::retain_refused_entry`],
/// in increasing order of how settled the disposition is. It is monotonic and cannot mislabel in
/// practice: `Preserved` and `PreservationUnknown` are both R2f1b-terminal and neither has an
/// outgoing edge, so a checkout can never legitimately move down this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CheckoutRetentionV1 {
    /// The deletion gate refused on custody evidence; no preservation claim was minted here.
    RefusedUnderCustody,
    /// A preservation transition returned AMBIGUOUS: the record on disk is protective either way,
    /// but which of the two states it holds is unknown to this process.
    ///
    /// **Named separately from `PreservationUnknown` (repair RE-6), because they are not the same
    /// disk state.** After an ambiguous *prepared* publication the record says
    /// `PreservationPrepared`, not `PreservationUnknown`, so labelling it the latter asserted a
    /// terminal state that is not there. It is also no longer a dead end: with repair RA a later
    /// barrier RESUMES a stranded `PreservationPrepared` to its terminal state, which is exactly
    /// why this arm must be distinguishable from one that is already terminal.
    PreservationAmbiguous,
    /// A durable `PreservationUnknown` claim exists. Terminal for R2f1b.
    PreservationUnknown,
    /// A durable `Preserved` claim exists. Terminal for R2f1b.
    Preserved,
}

#[derive(Clone)]
pub(super) struct WtEntry {
    pub(super) canonical_source: String,
    pub(super) worktree_path: String,
    pub(super) custody: WtCustodyV1,
    /// The materialization-time evidence a preservation claim is minted from (slice 2c1, P7).
    ///
    /// **Deliberately a separate field from `custody`, not a payload on
    /// [`WtCustodyV1::Protected`].** The two answer different questions and are genuinely
    /// independent: `custody` is the AUTHORITY question the deletion gate asks ("may this be
    /// deleted?") and must be answerable when no evidence was ever captured, while this is the
    /// EVIDENCE question the preservation barrier asks ("can a truthful claim be minted?"). Fusing
    /// them would make "protected, but its identities were never captured" unrepresentable — and
    /// that state is real, it is exactly what 2b1's
    /// `the_discriminator_alone_refuses_deletion_with_no_record_on_disk` exercises, and the
    /// fail-closed answer there is *refuse the deletion AND refuse to mint a claim*, not one or
    /// the other.
    pub(super) protection: Option<Box<ProtectedCheckoutV1>>,
}

pub(super) type MaterializationResultV1 =
    Result<(WtCustodyV1, Option<Box<ProtectedCheckoutV1>>), BridgeError>;

/// One durable snapshot of the materialization preparation flight. It is deliberately a
/// companion to the custody record: preparation owns the runner lifecycle while custody remains
/// the sole authority for checkout state transitions.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PreparationFlightRecordV1 {
    pub(super) schema_version: u16,
    pub(super) flight_id: PreparationFlightIdV1,
    pub(super) state: PreparationFlightStateV1,
}

/// The in-process claim is made before the detached task can perform a filesystem effect. The
/// durable companion record below is the cross-process truth; this mutex only lets the owner
/// retain an exact state while a caller drops its observer future.
pub(super) struct MaterializationPreparationFlightV1 {
    pub(super) id: PreparationFlightIdV1,
    pub(super) state: StdMutex<PreparationFlightStateV1>,
    pub(super) bound: Option<PreparationBoundV1>,
    pub(super) operation: StdMutex<Option<PreparationOperationV1>>,
    pub(super) journal: StdMutex<Option<Arc<PreparationFlightJournalV1>>>,
    pub(super) phase: AtomicU8,
    /// The observing configure future owns the only guard that can set this flag. The detached
    /// runner samples it exactly once between durable Open and add admission; after that sample,
    /// caller departure cannot cancel a committed materialization.
    pub(super) caller_departed: Arc<AtomicU8>,
    #[cfg(test)]
    pub(super) hooks: Arc<PreparationFlightTestHooks>,
}

pub(super) struct PreparationFlightCallerGuardV1 {
    pub(super) caller_departed: Arc<AtomicU8>,
    pub(super) armed: bool,
}

impl PreparationFlightCallerGuardV1 {
    pub(super) fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PreparationFlightCallerGuardV1 {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.caller_departed.compare_exchange(
                PREPARATION_CALLER_PRESENT,
                PREPARATION_CALLER_DEPARTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }
}

/// A detached runner may panic or be aborted after its result sender has been installed in the
/// active owner. The exit guard makes that failure observable to a backend-owned terminalizer;
/// otherwise the retained sender would leave configure waiting forever.
pub(super) struct PreparationRunnerExitGuardV1 {
    pub(super) exit: Option<oneshot::Sender<()>>,
    pub(super) completed: bool,
}

impl PreparationRunnerExitGuardV1 {
    pub(super) fn new(exit: oneshot::Sender<()>) -> Self {
        Self {
            exit: Some(exit),
            completed: false,
        }
    }

    pub(super) fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for PreparationRunnerExitGuardV1 {
    fn drop(&mut self) {
        if !self.completed {
            if let Some(exit) = self.exit.take() {
                let _ = exit.send(());
            }
        }
    }
}

impl MaterializationPreparationFlightV1 {
    pub(super) fn claim(
        #[cfg(test)] hooks: Arc<PreparationFlightTestHooks>,
        #[cfg(test)] bound: Option<PreparationBoundV1>,
    ) -> Result<Self, BridgeError> {
        #[cfg(not(test))]
        let bound = None;
        Ok(Self {
            id: PreparationFlightIdV1::mint()?,
            state: StdMutex::new(PreparationFlightStateV1::Open {}),
            bound,
            operation: StdMutex::new(None),
            journal: StdMutex::new(None),
            phase: AtomicU8::new(PreparationPublicationPhaseV1::Preparing.as_u8()),
            caller_departed: Arc::new(AtomicU8::new(PREPARATION_CALLER_PRESENT)),
            #[cfg(test)]
            hooks,
        })
    }

    pub(super) fn id(&self) -> &PreparationFlightIdV1 {
        &self.id
    }

    pub(super) fn record(&self, state: PreparationFlightStateV1) {
        *self.state.lock().unwrap_or_else(|error| error.into_inner()) = state;
    }

    pub(super) fn begin_operation(&self, operation: PreparationOperationV1) {
        *self
            .operation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(operation);
    }

    pub(super) fn set_journal(&self, journal: Arc<PreparationFlightJournalV1>) {
        *self
            .journal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(journal);
    }

    pub(super) fn expired_pre_barrier(
        &self,
    ) -> Option<(PreparationOperationV1, BoundedPreparationTransferReasonV1)> {
        if self.phase.load(Ordering::Acquire) != PreparationPublicationPhaseV1::Preparing.as_u8() {
            return None;
        }
        let operation = (*self
            .operation
            .lock()
            .unwrap_or_else(|error| error.into_inner()))?;
        let bound = self.bound.as_ref()?;
        bound
            .expired_reason(operation)
            .map(|reason| (operation, reason))
    }

    pub(super) fn begin_transfer(&self) -> bool {
        self.phase
            .compare_exchange(
                PreparationPublicationPhaseV1::Preparing.as_u8(),
                PreparationPublicationPhaseV1::TransferPublishing.as_u8(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(super) fn transfer_owned(&self) -> bool {
        self.phase.load(Ordering::Acquire)
            == PreparationPublicationPhaseV1::TransferPublishing.as_u8()
    }

    pub(super) fn phase(&self) -> PreparationPublicationPhaseV1 {
        PreparationPublicationPhaseV1::from_u8(self.phase.load(Ordering::Acquire))
    }

    pub(super) fn begin_failure_publication(&self) -> bool {
        self.phase
            .compare_exchange(
                PreparationPublicationPhaseV1::Preparing.as_u8(),
                PreparationPublicationPhaseV1::FailurePublishing.as_u8(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(super) fn begin_barrier_publication(&self) -> bool {
        if self
            .phase
            .compare_exchange(
                PreparationPublicationPhaseV1::Preparing.as_u8(),
                PreparationPublicationPhaseV1::BarrierPublishing.as_u8(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        *self
            .operation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        true
    }

    pub(super) fn journal(&self) -> Option<Arc<PreparationFlightJournalV1>> {
        self.journal
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(super) fn caller_guard(&self) -> PreparationFlightCallerGuardV1 {
        PreparationFlightCallerGuardV1 {
            caller_departed: self.caller_departed.clone(),
            armed: true,
        }
    }

    /// This is the one and only cancellation observation for a claimed preparation flight. The
    /// successful compare-and-exchange IS the false sample and commits the runner in one atomic
    /// transition, so cleanup cannot observe an uncommitted gap before custody admission.
    pub(super) fn commit_add_admission(&self) -> bool {
        self.caller_departed
            .compare_exchange(
                PREPARATION_CALLER_PRESENT,
                PREPARATION_CALLER_COMMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
    }

    pub(super) fn committed(&self) -> bool {
        self.caller_departed.load(Ordering::Acquire) == PREPARATION_CALLER_COMMITTED
    }

    pub(super) fn has_durable_terminal(&self) -> bool {
        preparation_state_is_terminal(&self.state.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

/// Backend-owned completion for a claimed preparation flight. A normal terminal publication
/// releases the active-flight entry; a publication failure leaves its typed debt here for the
/// cleanup/retirement owner to observe. This is intentionally separate from the caller's
/// one-shot result: observer departure must not erase a nonterminal durable-record failure.
pub(super) struct ActivePreparationFlightV1 {
    pub(super) flight: Arc<MaterializationPreparationFlightV1>,
    pub(super) completion: watch::Sender<Option<Result<(), BridgeError>>>,
    #[allow(dead_code)] // Read by T3 recovery; this slice must retain it without consuming it.
    pub(super) runner: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    pub(super) result: StdMutex<Option<oneshot::Sender<MaterializationResultV1>>>,
}

impl ActivePreparationFlightV1 {
    pub(super) fn new(flight: Arc<MaterializationPreparationFlightV1>) -> Self {
        let (completion, _receiver) = watch::channel(None);
        Self {
            flight,
            completion,
            runner: StdMutex::new(None),
            result: StdMutex::new(None),
        }
    }

    pub(super) fn completion(&self) -> watch::Receiver<Option<Result<(), BridgeError>>> {
        self.completion.subscribe()
    }

    pub(super) fn install_result(&self, result: oneshot::Sender<MaterializationResultV1>) {
        *self
            .result
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(result);
    }

    pub(super) fn install_runner(&self, runner: tokio::task::JoinHandle<()>) {
        *self
            .runner
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(runner);
    }

    pub(super) fn complete(&self, result: Result<(), BridgeError>) {
        if self.completion.borrow().is_none() {
            self.completion.send_replace(Some(result));
        }
    }

    pub(super) async fn send_result(&self, result: MaterializationResultV1) {
        if let Some(sender) = self
            .result
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = sender.send(result);
        }
        #[cfg(test)]
        self.flight.after_result_publication_for_test().await;
    }

    pub(super) async fn complete_with_result(
        &self,
        completion: Result<(), BridgeError>,
        result: MaterializationResultV1,
    ) {
        self.complete(completion);
        self.send_result(result).await;
    }
}

/// The runner's transfer inputs are grouped so the custody helper keeps the exact active owner
/// coupled to the registries it may transfer into. The flight itself is always derived from that
/// owner, avoiding a mismatched flight/owner pair across the transfer-versus-barrier boundary.
pub(super) struct PreparationFlightRunContextV1<'a> {
    pub(super) flights: &'a Arc<StdMutex<HashMap<String, Arc<ActivePreparationFlightV1>>>>,
    pub(super) recovery_flights:
        &'a Arc<StdMutex<HashMap<String, Arc<TransferredPreparationFlightV1>>>>,
    pub(super) session_key: &'a str,
    pub(super) owner: &'a Arc<ActivePreparationFlightV1>,
}

/// Recovery owns this exact active owner after a pre-effect transfer. Its `runner` field retains
/// the nonreturning operation future; no cleanup path is permitted to detach or discard it.
#[allow(dead_code)] // T3 is the first production recovery/inventory consumer.
pub(super) struct TransferredPreparationFlightV1 {
    pub(super) owner: Arc<ActivePreparationFlightV1>,
    pub(super) operation: PreparationOperationV1,
    pub(super) reason: BoundedPreparationTransferReasonV1,
}

pub(super) enum PreparationControlRootStateV1 {
    Unpinned,
    Pinning,
    Pinned(Arc<PinnedDirectoryV1>),
}

pub(super) struct PreparationControlRootV1 {
    pub(super) path: PathBuf,
    pub(super) state: StdMutex<PreparationControlRootStateV1>,
    pub(super) pinned: Condvar,
    #[cfg(test)]
    pub(super) hooks: Arc<PreparationFlightTestHooks>,
}

impl PreparationControlRootV1 {
    pub(super) fn new(path: PathBuf, #[cfg(test)] hooks: Arc<PreparationFlightTestHooks>) -> Self {
        Self {
            path,
            state: StdMutex::new(PreparationControlRootStateV1::Unpinned),
            pinned: Condvar::new(),
            #[cfg(test)]
            hooks,
        }
    }

    pub(super) fn begin_pin_after_owner_published(&self) -> bool {
        let mut held = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(&*held, PreparationControlRootStateV1::Unpinned) {
            *held = PreparationControlRootStateV1::Pinning;
            true
        } else {
            false
        }
    }

    pub(super) fn open_claimed_for_session_admission(&self) -> Result<(), BridgeError> {
        #[cfg(test)]
        self.hooks.block_control_root_pin_for_test();
        let opened = PinnedDirectoryV1::open(&self.path, "preparation flight root")
            .map(Arc::new)
            .map_err(|_| BridgeError::StoreFailure);
        let mut held = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let result = match opened {
            Ok(root) if matches!(&*held, PreparationControlRootStateV1::Pinning) => {
                *held = PreparationControlRootStateV1::Pinned(root);
                Ok(())
            }
            Ok(_) => Err(BridgeError::StoreFailure),
            Err(error) => {
                *held = PreparationControlRootStateV1::Unpinned;
                Err(error)
            }
        };
        self.pinned.notify_all();
        result
    }

    pub(super) fn pin_is_pending(&self) -> bool {
        matches!(
            &*self.state.lock().unwrap_or_else(|error| error.into_inner()),
            PreparationControlRootStateV1::Pinning
        )
    }

    pub(super) fn pinned_root(&self) -> Result<Arc<PinnedDirectoryV1>, BridgeError> {
        let mut held = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            match &*held {
                PreparationControlRootStateV1::Pinned(root) => {
                    pinned_root_unchanged(root).map_err(|_| BridgeError::StoreFailure)?;
                    return Ok(root.clone());
                }
                PreparationControlRootStateV1::Pinning => {
                    held = self
                        .pinned
                        .wait(held)
                        .unwrap_or_else(|error| error.into_inner());
                }
                PreparationControlRootStateV1::Unpinned => return Err(BridgeError::StoreFailure),
            }
        }
    }
}

/// Descriptor-safe, parent-synced companion record for one materialization flight. It is not a
/// custody transition and therefore cannot add an edge to the frozen custody table.
pub(super) struct PreparationFlightJournalV1 {
    pub(super) control_root: Arc<PreparationControlRootV1>,
    pub(super) record_name: OsString,
    pub(super) flight_id: PreparationFlightIdV1,
}

impl PreparationFlightJournalV1 {
    pub(super) fn new(
        control_root: Arc<PreparationControlRootV1>,
        worktree_path: &str,
        flight_id: PreparationFlightIdV1,
    ) -> Result<Self, BridgeError> {
        let record_path = format!("{worktree_path}{PREPARATION_FLIGHT_RECORD_SUFFIX}");
        let record_name = Path::new(&record_path)
            .file_name()
            .map(OsStr::to_os_string)
            .ok_or(BridgeError::StoreFailure)?;
        Ok(Self {
            control_root,
            record_name,
            flight_id,
        })
    }

    pub(super) fn root(&self) -> Result<Arc<PinnedDirectoryV1>, BridgeError> {
        self.control_root.pinned_root()
    }

    pub(super) fn root_pin_is_pending(&self) -> bool {
        self.control_root.pin_is_pending()
    }

    pub(super) fn publish_with_root(
        &self,
        root: &PinnedDirectoryV1,
        state: PreparationFlightStateV1,
        first: bool,
    ) -> Result<(), BridgeError> {
        let bytes = serde_json::to_vec(&PreparationFlightRecordV1 {
            schema_version: PREPARATION_FLIGHT_RECORD_SCHEMA_V1,
            flight_id: self.flight_id.clone(),
            state,
        })
        .map_err(|_| BridgeError::StoreFailure)?;
        let nonce = PreparationFlightIdV1::mint().map_err(|_| BridgeError::StoreFailure)?;
        let suffix = &nonce.as_str()[PreparationFlightIdV1::PREFIX.len()..];
        let mut staged_name = self.record_name.clone();
        staged_name.push(format!(".staging-{suffix}"));
        let staged_path = root.canonical_path().join(&staged_name);
        let mut staged = open_options_create_new_owner_private()
            .open(&staged_path)
            .map_err(|_| BridgeError::StoreFailure)?;
        staged
            .write_all(&bytes)
            .and_then(|()| staged.sync_all())
            .map_err(|_| BridgeError::StoreFailure)?;
        let source = RegularChildRefV1::new(&staged_name, &staged);
        let published = if first {
            root.publish_new_regular_child(source, &self.record_name, "preparation flight record")
        } else {
            root.replace_regular_child(source, &self.record_name, "preparation flight record")
        }
        .map_err(|_| BridgeError::StoreFailure)?;
        match published {
            CustodyPublicationV1::Durable { .. } => Ok(()),
            CustodyPublicationV1::ParentSyncAmbiguous(_)
            | CustodyPublicationV1::TargetIdentityUnverified(_)
            | CustodyPublicationV1::RenameOutcomeUnverified(_) => Err(BridgeError::StoreFailure),
        }
    }

    pub(super) fn publish(
        &self,
        state: PreparationFlightStateV1,
        first: bool,
    ) -> Result<(), BridgeError> {
        let root = self.root()?;
        self.publish_with_root(&root, state, first)
    }

    pub(super) fn decode_record(
        &self,
        file: &std::fs::File,
    ) -> Result<PreparationFlightRecordV1, BridgeError> {
        let mut existing = file.try_clone().map_err(|_| BridgeError::StoreFailure)?;
        let mut bytes = Vec::new();
        existing
            .read_to_end(&mut bytes)
            .map_err(|_| BridgeError::StoreFailure)?;
        let record: PreparationFlightRecordV1 =
            serde_json::from_slice(&bytes).map_err(|_| BridgeError::StoreFailure)?;
        if record.schema_version != PREPARATION_FLIGHT_RECORD_SCHEMA_V1
            || record.flight_id != self.flight_id
        {
            return Err(BridgeError::StoreFailure);
        }
        Ok(record)
    }

    pub(super) fn publish_terminal(
        &self,
        state: PreparationFlightStateV1,
    ) -> Result<(), BridgeError> {
        let root = self.root()?;
        let exists = root
            .child_entry_exists(&self.record_name, "preparation flight record")
            .map_err(|_| BridgeError::StoreFailure)?;
        if !exists && self.publish_with_root(&root, state.clone(), true).is_ok() {
            return Ok(());
        }
        root.with_existing_regular_child_lease(
            &self.record_name,
            "preparation flight record",
            |existing| -> Result<(), BridgeError> {
                let record = self.decode_record(existing)?;
                let allowed = matches!(
                    (&record.state, &state),
                    (
                        PreparationFlightStateV1::Open {},
                        PreparationFlightStateV1::Transferred { .. }
                    ) | (
                        PreparationFlightStateV1::Open {},
                        PreparationFlightStateV1::Failed { .. }
                    ) | (
                        PreparationFlightStateV1::BarrierSynced {},
                        PreparationFlightStateV1::Settled {}
                    ) | (
                        PreparationFlightStateV1::BarrierSynced {},
                        PreparationFlightStateV1::Failed { .. }
                    )
                );
                if !allowed {
                    return Err(BridgeError::StoreFailure);
                }
                #[cfg(test)]
                self.control_root
                    .hooks
                    .block_initial_open_publish_if_armed();
                self.publish_with_root(&root, state.clone(), false)
            },
        )
        .map_err(|_| BridgeError::StoreFailure)??;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn fail_next_parent_sync_for_test(&self) {
        if let Ok(root) = self.root() {
            root.fail_sync_on_nth_call_for_test(1);
        }
    }
}

pub(super) fn preparation_failure_state() -> PreparationFlightStateV1 {
    PreparationFlightStateV1::Failed {
        cause: BoundedCauseV1 {
            failure_class: DiagnosticFailureClass::Persistence,
            code: DiagnosticCode::build(
                "bridge.worktree_preparation_failed",
                &DiagnosticRedactor::default(),
            )
            .expect("static preparation flight diagnostic code is valid"),
            deepest_cause: None,
            cause_truncated: false,
            evidence_overflow: false,
            dependency_set: None,
        },
    }
}

pub(super) fn preparation_caller_departed_failure_state() -> PreparationFlightStateV1 {
    PreparationFlightStateV1::Failed {
        cause: BoundedCauseV1 {
            failure_class: DiagnosticFailureClass::Canceled,
            code: DiagnosticCode::build(
                "bridge.worktree_preparation_caller_departed",
                &DiagnosticRedactor::default(),
            )
            .expect("static preparation flight diagnostic code is valid"),
            deepest_cause: None,
            cause_truncated: false,
            evidence_overflow: false,
            dependency_set: None,
        },
    }
}

pub(super) fn preparation_state_is_terminal(state: &PreparationFlightStateV1) -> bool {
    match state {
        PreparationFlightStateV1::Open {} | PreparationFlightStateV1::BarrierSynced {} => false,
        PreparationFlightStateV1::Settled {}
        | PreparationFlightStateV1::Transferred { .. }
        | PreparationFlightStateV1::Failed { .. } => true,
    }
}

pub(super) async fn publish_preparation_state(
    journal: Arc<PreparationFlightJournalV1>,
    flight: Arc<MaterializationPreparationFlightV1>,
    state: PreparationFlightStateV1,
    first: bool,
) -> Result<(), BridgeError> {
    #[cfg(test)]
    if preparation_state_is_terminal(&state) && flight.terminal_publication_fails_for_test() {
        return Err(BridgeError::StoreFailure);
    }
    let terminal = preparation_state_is_terminal(&state);
    let durable_state = state.clone();
    tokio::task::spawn_blocking(move || {
        if terminal {
            journal.publish_terminal(durable_state)
        } else {
            journal.publish(durable_state, first)
        }
    })
    .await
    .map_err(|_| BridgeError::StoreFailure)??;
    flight.record(state);
    #[cfg(test)]
    if terminal {
        flight.terminal_recorded_for_test();
    }
    #[cfg(not(test))]
    let _ = terminal;
    Ok(())
}

pub(super) async fn publish_runner_exit_failure(
    journal: Arc<PreparationFlightJournalV1>,
    flight: Arc<MaterializationPreparationFlightV1>,
) -> Result<(), BridgeError> {
    publish_preparation_state(journal, flight, preparation_failure_state(), false).await
}

pub(super) async fn terminalize_preparation_runner_exit(
    flights: Arc<StdMutex<HashMap<String, Arc<ActivePreparationFlightV1>>>>,
    session_key: String,
    owner: Arc<ActivePreparationFlightV1>,
) {
    match owner.flight.phase() {
        PreparationPublicationPhaseV1::TransferPublishing => return,
        PreparationPublicationPhaseV1::Preparing if !owner.flight.begin_failure_publication() => {
            return;
        }
        PreparationPublicationPhaseV1::Preparing
        | PreparationPublicationPhaseV1::FailurePublishing
        | PreparationPublicationPhaseV1::BarrierPublishing => {}
    }
    let runner_error =
        BridgeError::agent_crashed("materialization preparation runner exited unexpectedly");
    let completion = if owner.flight.has_durable_terminal() {
        Ok(())
    } else if let Some(journal) = owner.flight.journal() {
        match publish_runner_exit_failure(journal, owner.flight.clone()).await {
            Ok(()) => Ok(()),
            Err(error) => Err(error),
        }
    } else {
        Err(BridgeError::StoreFailure)
    };
    let result = Err(completion.as_ref().err().cloned().unwrap_or(runner_error));
    owner.complete_with_result(completion.clone(), result).await;
    if completion.is_ok() {
        let mut active = flights.lock().unwrap_or_else(|error| error.into_inner());
        if active
            .get(&session_key)
            .is_some_and(|current| Arc::ptr_eq(current, &owner))
        {
            active.remove(&session_key);
        }
    }
}

/// Move an expired pre-effect runner into the backend's recovery inventory.
pub(super) async fn transfer_preparation_flight(
    flights: &Arc<StdMutex<HashMap<String, Arc<ActivePreparationFlightV1>>>>,
    recovery_flights: &Arc<StdMutex<HashMap<String, Arc<TransferredPreparationFlightV1>>>>,
    session_key: &str,
    owner: &Arc<ActivePreparationFlightV1>,
    operation: PreparationOperationV1,
    reason: BoundedPreparationTransferReasonV1,
) -> Result<bool, BridgeError> {
    if !owner.flight.begin_transfer() {
        return Ok(false);
    }
    let Some(journal) = owner.flight.journal() else {
        owner
            .complete_with_result(
                Err(BridgeError::StoreFailure),
                Err(BridgeError::StoreFailure),
            )
            .await;
        return Err(BridgeError::StoreFailure);
    };
    let state = PreparationFlightStateV1::Transferred {
        reason: reason.clone(),
    };
    let deferred = journal.root_pin_is_pending();
    if deferred {
        let delayed_journal = journal.clone();
        let delayed_flight = owner.flight.clone();
        let delayed_owner = owner.clone();
        std::mem::drop(tokio::spawn(async move {
            delayed_owner.complete(
                publish_preparation_state(delayed_journal, delayed_flight, state, false).await,
            );
        }));
    } else if let Err(error) =
        publish_preparation_state(journal, owner.flight.clone(), state, false).await
    {
        owner
            .complete_with_result(Err(error.clone()), Err(error.clone()))
            .await;
        return Err(error);
    }
    let recovered = Arc::new(TransferredPreparationFlightV1 {
        owner: owner.clone(),
        operation,
        reason,
    });
    let registry_moved = {
        let mut recovery = recovery_flights
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if recovery.contains_key(session_key) {
            false
        } else {
            recovery.insert(session_key.to_owned(), recovered);
            let mut active = flights.lock().unwrap_or_else(|error| error.into_inner());
            if active
                .get(session_key)
                .is_some_and(|current| Arc::ptr_eq(current, owner))
            {
                active.remove(session_key);
                true
            } else {
                recovery.remove(session_key);
                false
            }
        }
    };
    if !registry_moved {
        owner
            .complete_with_result(
                Err(BridgeError::StoreFailure),
                Err(BridgeError::StoreFailure),
            )
            .await;
        return Err(BridgeError::StoreFailure);
    }
    let result = Err(BridgeError::ConfigInvalid {
        reason: format!(
            "preparation transferred before effect admission at {}",
            operation.as_str()
        ),
    });
    if deferred {
        owner.send_result(result).await;
    } else {
        owner.complete_with_result(Ok(()), result).await;
    }
    Ok(true)
}
/// How long a blocking test gate waits to be released before giving up and proceeding.
///
/// These gates park a blocking-pool thread until the test releases them. If the test panics
/// FIRST — an assertion failure, or a `remove_dir` that returns `ENOTEMPTY` — the unwind drops
/// the runtime and `BlockingPool::shutdown` joins the parked thread forever, so a clean red
/// becomes an unbounded hang with the test binary at 0% CPU. That turned one 3d-T2 assertion
/// failure into a 3-hour CI verify before anyone learned what had failed.
///
/// The bound is orders of magnitude above any legitimate hold (tests hold these gates across a
/// few assertions), so it never changes the behavior of a passing test. It only converts "hang
/// forever" into "proceed, and let the real failure surface".
#[cfg(test)]
pub(super) const TEST_GATE_RELEASE_BOUND: Duration = Duration::from_secs(30);

/// Wait for a blocking test gate's release flag, bounded by [`TEST_GATE_RELEASE_BOUND`].
/// Wait for a gate's release, bounded, recording a timeout on the OWNING hooks instance.
///
/// Releasing the blocking thread is necessary — otherwise runtime drop hangs — but releasing it
/// SILENTLY lets a test pass for the wrong reason. Concretely, in
/// `terminal_replacement_serializes_exact_open_writers`, if the controller stalls past the bound
/// the first writer publishes its terminal and drops its lease; the second writer then gets the
/// expected `StoreFailure` because the record is already terminal, NOT because it contended — and
/// every assertion still passes, with the serialization schedule never exercised.
///
/// The record lives on the hooks instance, NOT in a process-global: tests run in parallel, each
/// with its own hooks, so a global would let one test's timeout fail whichever test dropped first
/// while the owning test passed — an attribution bug inside an attribution fix.
#[cfg(test)]
pub(super) fn await_test_gate_release(
    timed_out: &StdMutex<Option<String>>,
    released: &StdMutex<bool>,
    release: &Condvar,
    gate: &str,
) {
    // ONE absolute deadline. Passing the full bound to each `wait_timeout` would restart the
    // clock on every spurious wakeup, so the "bound" could be extended indefinitely.
    let deadline = std::time::Instant::now() + TEST_GATE_RELEASE_BOUND;
    let mut held = released.lock().unwrap_or_else(|error| error.into_inner());
    while !*held {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            *timed_out.lock().unwrap_or_else(|error| error.into_inner()) = Some(gate.to_owned());
            eprintln!(
                "test gate `{gate}` was never released within {TEST_GATE_RELEASE_BOUND:?} — \
                 releasing the blocking thread so the real failure can surface; the owning test \
                 will fail on this record"
            );
            return;
        };
        let (next, _timeout) = release
            .wait_timeout(held, remaining)
            .unwrap_or_else(|error| error.into_inner());
        held = next;
    }
}

#[cfg(test)]
impl Drop for PreparationFlightTestHooks {
    fn drop(&mut self) {
        // Never panic while already unwinding: the test's own failure is the better diagnostic.
        if std::thread::panicking() {
            return;
        }
        let timed_out = self
            .timed_out_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = timed_out {
            panic!(
                "test gate `{gate}` blew its {TEST_GATE_RELEASE_BOUND:?} deadline; the gated \
                 schedule was NOT exercised, so this test's result is not evidence"
            );
        }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct PreparationFlightTestHooks {
    /// Set when one of this instance's gates blew its deadline; asserted on drop.
    pub(super) timed_out_gate: StdMutex<Option<String>>,
    pub(super) open_count: AtomicUsize,
    pub(super) open: Notify,
    pub(super) pause_after_open: AtomicBool,
    pub(super) release_after_open: Notify,
    pub(super) fail_initial_open_parent_sync: AtomicBool,
    pub(super) block_initial_open_publish: AtomicBool,
    pub(super) initial_open_publish_entered_count: AtomicUsize,
    pub(super) initial_open_publish_entered: Notify,
    pub(super) initial_open_publish_released: StdMutex<bool>,
    pub(super) initial_open_publish_release: Condvar,
    pub(super) block_control_root_pin: AtomicBool,
    pub(super) control_root_pin_entered_count: AtomicUsize,
    pub(super) control_root_pin_entered: Notify,
    pub(super) control_root_pin_released: StdMutex<bool>,
    pub(super) control_root_pin_release: Condvar,
    pub(super) result_publication_count: AtomicUsize,
    pub(super) result_published: Notify,
    pub(super) pause_after_result_publication: AtomicBool,
    pub(super) release_after_result_publication: Notify,
    pub(super) add_admission_count: AtomicUsize,
    pub(super) add_admission: Notify,
    pub(super) pause_after_add_admission: AtomicBool,
    pub(super) release_after_add_admission: Notify,
    pub(super) add_count: AtomicUsize,
    pub(super) add: Notify,
    pub(super) pause_after_add: AtomicBool,
    pub(super) release_after_add: Notify,
    pub(super) terminal_count: AtomicUsize,
    pub(super) terminal: Notify,
    pub(super) fail_terminal_publication: AtomicBool,
    pub(super) block_custody_sync: AtomicBool,
    pub(super) custody_sync_entered_count: AtomicUsize,
    pub(super) custody_sync_entered: Notify,
    pub(super) custody_sync_released: StdMutex<bool>,
    pub(super) custody_sync_release: Condvar,
}

#[cfg(test)]
impl PreparationFlightTestHooks {
    pub(super) async fn after_open(&self) {
        self.open_count.fetch_add(1, Ordering::SeqCst);
        self.open.notify_waiters();
        if self.pause_after_open.swap(false, Ordering::SeqCst) {
            self.release_after_open.notified().await;
        }
    }

    pub(super) fn take_initial_open_parent_sync_failure(&self) -> bool {
        self.fail_initial_open_parent_sync
            .swap(false, Ordering::SeqCst)
    }

    pub(super) fn arm_nonreturning_initial_open_publish(&self) {
        *self
            .initial_open_publish_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = false;
        self.block_initial_open_publish
            .store(true, Ordering::SeqCst);
    }

    pub(super) fn block_initial_open_publish_if_armed(&self) {
        if self
            .block_initial_open_publish
            .swap(false, Ordering::SeqCst)
        {
            self.initial_open_publish_entered_count
                .fetch_add(1, Ordering::SeqCst);
            self.initial_open_publish_entered.notify_waiters();
            await_test_gate_release(
                &self.timed_out_gate,
                &self.initial_open_publish_released,
                &self.initial_open_publish_release,
                "initial_open_publish",
            );
        }
    }

    pub(super) async fn wait_for_initial_open_publish(&self) {
        while self
            .initial_open_publish_entered_count
            .load(Ordering::SeqCst)
            == 0
        {
            self.initial_open_publish_entered.notified().await;
        }
    }

    pub(super) fn release_initial_open_publish(&self) {
        *self
            .initial_open_publish_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.initial_open_publish_release.notify_all();
    }

    pub(super) fn arm_nonreturning_control_root_pin(&self) {
        *self
            .control_root_pin_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = false;
        self.block_control_root_pin.store(true, Ordering::SeqCst);
    }

    pub(super) fn block_control_root_pin_for_test(&self) {
        if self.block_control_root_pin.swap(false, Ordering::SeqCst) {
            self.control_root_pin_entered_count
                .fetch_add(1, Ordering::SeqCst);
            self.control_root_pin_entered.notify_waiters();
            await_test_gate_release(
                &self.timed_out_gate,
                &self.control_root_pin_released,
                &self.control_root_pin_release,
                "control_root_pin",
            );
        }
    }

    pub(super) async fn wait_for_control_root_pin(&self) {
        while self.control_root_pin_entered_count.load(Ordering::SeqCst) == 0 {
            self.control_root_pin_entered.notified().await;
        }
    }

    pub(super) fn release_control_root_pin(&self) {
        *self
            .control_root_pin_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.control_root_pin_release.notify_all();
    }

    pub(super) async fn after_result_publication(&self) {
        self.result_publication_count.fetch_add(1, Ordering::SeqCst);
        self.result_published.notify_waiters();
        if self
            .pause_after_result_publication
            .swap(false, Ordering::SeqCst)
        {
            self.release_after_result_publication.notified().await;
        }
    }

    pub(super) async fn wait_for_result_publication(&self) {
        while self.result_publication_count.load(Ordering::SeqCst) == 0 {
            self.result_published.notified().await;
        }
    }

    pub(super) async fn after_add_admission(&self) {
        self.add_admission_count.fetch_add(1, Ordering::SeqCst);
        self.add_admission.notify_waiters();
        if self.pause_after_add_admission.swap(false, Ordering::SeqCst) {
            self.release_after_add_admission.notified().await;
        }
    }

    pub(super) async fn after_add(&self) {
        self.add_count.fetch_add(1, Ordering::SeqCst);

        self.add.notify_waiters();
        if self.pause_after_add.swap(false, Ordering::SeqCst) {
            self.release_after_add.notified().await;
        }
    }

    pub(super) fn arm_nonreturning_custody_sync(&self) {
        *self
            .custody_sync_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = false;
        self.block_custody_sync.store(true, Ordering::SeqCst);
    }

    pub(super) fn block_custody_sync_if_armed(&self) {
        if self.block_custody_sync.swap(false, Ordering::SeqCst) {
            self.custody_sync_entered_count
                .fetch_add(1, Ordering::SeqCst);
            self.custody_sync_entered.notify_waiters();
            await_test_gate_release(
                &self.timed_out_gate,
                &self.custody_sync_released,
                &self.custody_sync_release,
                "custody_sync",
            );
        }
    }

    pub(super) async fn wait_for_custody_sync(&self) {
        while self.custody_sync_entered_count.load(Ordering::SeqCst) == 0 {
            self.custody_sync_entered.notified().await;
        }
    }

    pub(super) fn release_custody_sync(&self) {
        *self
            .custody_sync_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.custody_sync_release.notify_all();
    }

    pub(super) fn terminal_publication_fails(&self) -> bool {
        self.fail_terminal_publication.load(Ordering::SeqCst)
    }

    pub(super) fn terminal_recorded(&self) {
        self.terminal_count.fetch_add(1, Ordering::SeqCst);
        self.terminal.notify_waiters();
    }

    pub(super) async fn wait_for_open(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.open_count.load(Ordering::SeqCst) == 0 {
                let notified = self.open.notified();
                if self.open_count.load(Ordering::SeqCst) == 0 {
                    notified.await;
                }
            }
        })
        .await
        .expect("preparation test timed out waiting for durable Open");
    }

    pub(super) async fn wait_for_add_admission(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.add_admission_count.load(Ordering::SeqCst) == 0 {
                let notified = self.add_admission.notified();
                if self.add_admission_count.load(Ordering::SeqCst) == 0 {
                    notified.await;
                }
            }
        })
        .await
        .expect("preparation test timed out waiting for committed add admission");
    }

    pub(super) async fn wait_for_add(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.add_count.load(Ordering::SeqCst) == 0 {
                let notified = self.add.notified();
                if self.add_count.load(Ordering::SeqCst) == 0 {
                    notified.await;
                }
            }
        })
        .await
        .expect("preparation test timed out waiting for custody-aware add");
    }

    pub(super) async fn wait_for_terminal(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.terminal_count.load(Ordering::SeqCst) == 0 {
                let notified = self.terminal.notified();
                if self.terminal_count.load(Ordering::SeqCst) == 0 {
                    notified.await;
                }
            }
        })
        .await
        .expect("preparation test timed out waiting for terminal publication");
    }
}

#[cfg(test)]
impl MaterializationPreparationFlightV1 {
    pub(super) async fn after_open_for_test(&self) {
        self.hooks.after_open().await;
    }

    pub(super) fn fail_initial_open_parent_sync_for_test(&self) -> bool {
        self.hooks.take_initial_open_parent_sync_failure()
    }

    pub(super) fn block_initial_open_publish_for_test(&self) {
        self.hooks.block_initial_open_publish_if_armed();
    }

    pub(super) async fn after_result_publication_for_test(&self) {
        self.hooks.after_result_publication().await;
    }

    pub(super) async fn after_add_admission_for_test(&self) {
        self.hooks.after_add_admission().await;
    }

    pub(super) async fn after_add_for_test(&self) {
        self.hooks.after_add().await;
    }

    pub(super) fn terminal_publication_fails_for_test(&self) -> bool {
        self.hooks.terminal_publication_fails()
    }

    pub(super) fn block_custody_sync_for_test(&self) {
        self.hooks.block_custody_sync_if_armed();
    }
    pub(super) fn terminal_recorded_for_test(&self) {
        self.hooks.terminal_recorded();
    }
}

/// Everything a later preservation transition needs, captured at materialization under the custody
/// cell and retained for the checkout's lifetime (2b2 opus S-9 / sol S-3).
///
/// The 2b2 writer observed all four object identities by descriptor to publish `LiveProtected` —
/// and then discarded them, because `LiveProtected` FORBIDS a claim. At preservation time the
/// objects can no longer be trusted to be the same ones, so re-observing them is not a
/// substitute: it would mint a claim over whatever now occupies those paths.
#[derive(Clone, Debug)]
pub(super) struct ProtectedCheckoutV1 {
    /// The binding the custodian re-enters with: it carries the custody id (the cell key), the
    /// attempt identity, the node ref, and the frozen plan the claim repeats.
    pub(super) binding: bridge_core::execution_policy::BoundWorktreeCustodyV1,
    /// The four object identities, observed by descriptor at materialization.
    pub(super) identities: MaterializedIdentitiesV1,
    /// The recovery locator the materializing add proved. Git-level registration is NOT re-probed
    /// at preservation time — no `WorktreeProvider` operation exposes it, and inventing one is a
    /// later slice's — so the claim reports this answer, downgraded to
    /// [`RecoveryLocatorV1::RegistrationUnproven`] whenever the descriptor reverification fails.
    pub(super) locator: crate::custody::RecoveryLocatorV1,
}
