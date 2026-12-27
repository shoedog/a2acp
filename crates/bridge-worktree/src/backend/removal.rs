use super::*;

/// How a mapped checkout is governed — the discriminator the fail-closed deletion gate reads.
///
/// `WtEntry` is exactly the value that flows to the removal block in [`run_cleanup_flight`]:
/// every construction site copies into `WtState`, `entry_for_cleanup` clones it into
/// `state.entry`, and the removal block dereferences it. So a discriminator set at construction
/// is visible verbatim at the one place a checkout can be deleted.
///
/// All four production construction sites set [`Self::Legacy`] in slice 2b1 — the V3 writer and
/// its routing are 2b2's — so production behaviour is unchanged by the discriminator alone. What
/// is *not* unchanged is the disk arm of the gate, which applies to every entry regardless.
///
/// [`run_cleanup_flight`]: WorktreeBackend::run_cleanup_flight
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WtCustodyV1 {
    /// A V2 checkout: a `.meta.json` sidecar, no custody record, no protective state machine.
    /// Ordinary cleanup deletes it exactly as it did before this slice.
    Legacy,
    /// An R2f1b V3 checkout under custody. Never deleted here — 2a's
    /// `CustodySweepDispositionV1::authorizes_checkout_removal` is exhaustively false for every
    /// custody state, and the removal block inherits that refusal.
    Protected,
}

/// Why the removal block declined to delete a checkout.
///
/// Recorded rather than collapsed to a bool because the three arms mean operationally different
/// things: one is the in-memory discriminator, one is durable truth on disk contradicting it, and
/// one is the gate being unable to read durable truth at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CheckoutRemovalRefusalV1 {
    /// The mapped entry is custody-discriminated.
    Discriminated,
    /// The entry says legacy but a V3 custody record exists beside the checkout. Durable truth
    /// wins: the record is the authority, the in-memory discriminator is a cache of it.
    RecordPresent,
    /// Durable truth could not be read. Fail closed.
    ProbeInconclusive(String),
    /// The checkout's publication cell is held by another actor, so a writer may be mid-transition
    /// on this very target. Fail closed: an uninspectable custody cell is unknown, and unknown
    /// never licenses deletion (§5.2).
    CellContended(String),
}

impl CheckoutRemovalRefusalV1 {
    pub(super) fn reason(&self) -> &'static str {
        match self {
            Self::Discriminated => "entry is custody-discriminated",
            Self::RecordPresent => "a V3 custody record exists beside the checkout",
            Self::ProbeInconclusive(_) => "the custody record could not be read",
            Self::CellContended(_) => "the checkout publication cell is held by another owner",
        }
    }

    pub(super) fn detail(&self) -> &str {
        match self {
            Self::Discriminated | Self::RecordPresent => "",
            Self::ProbeInconclusive(detail) | Self::CellContended(detail) => detail,
        }
    }
}

/// The gate's held window: the publication cell, taken with the REFUSING acquirer, spanning
/// probe → removal (slice 2b2, S7).
///
/// **Why this exists.** 2b1's gate probed for a record and then removed, with nothing serializing
/// the two: a writer publishing `ProtectionPrepared` inside that window makes the gate delete a
/// checkout that is protected on disk by the time the `remove` lands. That was deliberate in 2b1
/// (no writer existed) and is wrong the moment one does.
///
/// **Why the publication cell and not the custody cell.** The gate cannot name the custody cell —
/// the custody id lives inside the record, and the gate's discipline is presence-not-content, so
/// it must never depend on decoding one (a corrupt record must still protect). The canonical
/// target path is the only key both the writer and the gate certainly share.
///
/// This SUPERSEDES the 2b1 dual-review ledger's assignment of "hold the refusing custody lock
/// across probe→removal→settlement" to 2c1 (sol SMELL-1): the writer landing here is exactly what
/// made it due now. What remains 2c1's is holding it across *settlement*, which needs the typed
/// retained/refused disposition 2c1 mints.
pub(super) struct CheckoutRemovalWindowV1 {
    pub(super) _cell: crate::custody_lock::PublicationLockGuardV1,
}

impl CheckoutRemovalWindowV1 {
    /// `Ok(None)` means no cell is needed because the enclosing root does not exist: the checkout
    /// is gone, there is nothing for a writer to be publishing about, and refusing there would
    /// permanently wedge the ordinary legacy cleanup of an already-vanished worktree — the same
    /// ruling 2b1 made for `probe_custody_record_presence`'s missing-directory arm. Every other
    /// failure to enter the cell refuses.
    pub(super) fn enter(entry: &WtEntry) -> Result<Option<Self>, CheckoutRemovalRefusalV1> {
        let Some(root) = Path::new(&entry.worktree_path).parent() else {
            return Err(CheckoutRemovalRefusalV1::ProbeInconclusive(format!(
                "worktree path has no enclosing root: {}",
                entry.worktree_path
            )));
        };
        // The root check must come BEFORE the cell attempt, not after it (repair R6). Entering
        // the cell goes through `liveness::open_persistent_lock_file`, which does
        // `create_dir_all(<root>/.custody-locks)` — so on a vanished root the old order RE-CREATED
        // the `[worktrees].root` tree from a TEARDOWN path, and the `Unavailable` arm it keyed the
        // `Ok(None)` answer on could never fire, because `create_dir_all` had already succeeded.
        // The documented vanished-root behaviour was therefore unreachable and the code did the
        // opposite of what it claimed.
        match root.try_exists() {
            // Root gone: the checkout is gone, there is nothing for a writer to be publishing
            // about, and refusing here would permanently wedge the ordinary legacy cleanup of an
            // already-vanished worktree — the same ruling 2b1 made for
            // `probe_custody_record_presence`'s missing-directory arm.
            Ok(false) => return Ok(None),
            Ok(true) => {}
            Err(error) => {
                return Err(CheckoutRemovalRefusalV1::ProbeInconclusive(format!(
                    "worktree root is unstattable: {error}"
                )))
            }
        }
        match crate::custody_lock::try_acquire_publication_lock_in(root, &entry.worktree_path) {
            Ok(cell) => Ok(Some(Self { _cell: cell })),
            Err(crate::custody_lock::CustodyLockRefusalV1::Contended(id)) => {
                Err(CheckoutRemovalRefusalV1::CellContended(id))
            }
            Err(crate::custody_lock::CustodyLockRefusalV1::Unavailable(_, error)) => {
                Err(CheckoutRemovalRefusalV1::ProbeInconclusive(format!(
                    "checkout publication cell is unavailable: {error}"
                )))
            }
        }
    }
}

/// The R2f1b fail-closed deletion gate. `None` authorizes removal; anything else refuses.
///
/// **Strength-independent and context-free by construction.** It takes only a `WtEntry`, so it
/// cannot consult a cleanup strength, a workflow outcome, or a cancellation cause even by
/// accident — which is the property `ExpiryClaim::Drop`, `BindingGuard::Drop`, and the idle
/// reaper need, since none of them has any of those things to offer.
///
/// **The discriminator/disk rule.** Durable truth is the record at
/// `custody_record_path(worktree_path)`; the discriminator is an in-memory cache of it. Removal
/// is authorized only when BOTH say unprotected, so the gate fails closed in either direction of
/// disagreement:
///
/// * discriminated but no record on disk (a crash between marking and publishing, or a record
///   an actor deleted) — refuse;
/// * legacy discriminator but a record present (a V3 checkout reached through a legacy code
///   path, or a discriminator lost across a restart) — refuse;
/// * the probe cannot answer — refuse.
///
/// The disk arm is what makes the gate survive a process restart, which the discriminator alone
/// cannot: after a crash the map is empty and every rebuilt entry is `Legacy`.
pub(super) fn checkout_removal_refusal(entry: &WtEntry) -> Option<CheckoutRemovalRefusalV1> {
    if entry.custody == WtCustodyV1::Protected {
        return Some(CheckoutRemovalRefusalV1::Discriminated);
    }
    // Blocking filesystem calls, deliberately: the removal block a few lines below already does
    // blocking `std::fs::remove_file` on this same path, and a stat is strictly cheaper.
    match probe_custody_record_presence(&entry.worktree_path) {
        CustodyRecordPresenceV1::ProvablyAbsent => None,
        CustodyRecordPresenceV1::Present => Some(CheckoutRemovalRefusalV1::RecordPresent),
        CustodyRecordPresenceV1::Inconclusive(detail) => {
            Some(CheckoutRemovalRefusalV1::ProbeInconclusive(detail))
        }
    }
}

/// Run §5.1's `preserve_after_cancel` for one mapped entry. The barrier's whole implementation.
///
/// **Platform exclusion, restated exactly (risk R-10, slice 2c1 review opus S5).** Off unix,
/// `DirectoryIdentityV1` carries no `dev`/`ino`, so `identities_reverify` requires
/// `dev.is_some()` and is therefore **always false** — not "degraded", always false. Every
/// preservation on a non-unix host consequently settles `PreservationUnknown{AmbiguousCleanup}`
/// with a downgraded locator, and `Preserved` is unreachable there. That is MORE protective than
/// the unix behaviour, never less, but it is a real claim-quality cost: an R2f2 consumer on such a
/// host can never be told a checkout was cleanly preserved.
///
/// Returns `None` when the entry is not custody-governed — a V2 checkout has nothing to preserve,
/// and this is what keeps the barrier byte-identical for every legacy path.
///
/// Blocking work (two file locks, a pinned directory, stage/fsync/rename/parent-sync) is offloaded
/// per `custody_lock.rs`'s acquisition contract, exactly as the 2b2 writer does.
pub(super) async fn preserve_entry_checkout(
    entry: &WtEntry,
    reason: PreservationReasonV1,
) -> PreservationOutcomeV1 {
    if entry.custody != WtCustodyV1::Protected {
        return PreservationOutcomeV1::Refused("checkout is not under R2f1b custody".to_string());
    }
    let Some(protection) = entry.protection.clone() else {
        // Protected by the discriminator, but the materialization evidence a claim is minted from
        // was never captured (or was lost with the process). Refusing is the only honest answer:
        // re-observing the objects now would mint a claim over whatever occupies those paths, and
        // that is precisely the substitution P7 exists to refuse. The checkout stays protected —
        // the gate refuses on the discriminator regardless of this answer.
        return PreservationOutcomeV1::Refused(
            "no retained materialization identities for this checkout".to_string(),
        );
    };
    let Some(worktree_root) = Path::new(&entry.worktree_path)
        .parent()
        .map(Path::to_path_buf)
    else {
        return PreservationOutcomeV1::Refused(format!(
            "worktree path has no enclosing root: {}",
            entry.worktree_path
        ));
    };
    let worktree_path = entry.worktree_path.clone();
    let created_wall_ms = wall_clock_ms();
    let joined = tokio::task::spawn_blocking(move || {
        let custodian = match WorktreeCustodianV1::enter(
            &worktree_root,
            &worktree_path,
            protection.binding.clone(),
        ) {
            Ok(custodian) => custodian,
            Err(error) => return PreservationOutcomeV1::from(error),
        };
        custodian.preserve_after_cancel(
            reason,
            &protection.identities,
            protection.locator,
            created_wall_ms,
        )
    })
    .await;
    match joined {
        Ok(outcome) => outcome,
        Err(error) => PreservationOutcomeV1::Refused(format!("preservation task failed: {error}")),
    }
}

/// What one capability removal settled on. Nothing here is a `Result`: a removal that did not
/// verifiably complete is not an error to propagate, it is a checkout that stayed on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CapabilityRemovalV1 {
    /// Minted, consumed, removed, tombstoned. The only arm that means the checkout is gone AND
    /// the record says so.
    Removed,
    /// Removed and verified gone, but the tombstone's publication outcome is unknown. The record
    /// is `DeleteAuthorized` or `Removed`; both are truthful about a checkout that no longer
    /// exists, and neither can lose work.
    RemovedRecordAmbiguous(String),
    /// The CAS refused, or the provider cannot consume a capability. Nothing was touched.
    MintRefused(String),
    /// The CAS's own publication was ambiguous, so no capability was minted and nothing was
    /// removed. The record is `LiveProtected` or `DeleteAuthorized` — protective either way.
    MintAmbiguous(String),
    /// Authority was minted and the removal did NOT verifiably complete. The record stays
    /// `DeleteAuthorized`, whose sweep disposition is `Recover`: the checkout is recovery-owned,
    /// and no re-mint is possible because the CAS refuses from that state.
    RemovalFailed(String),
}

impl CapabilityRemovalV1 {
    /// Is the checkout provably gone? Exhaustive so a later arm must be classified by decision.
    pub(super) fn checkout_is_gone(&self) -> bool {
        match self {
            Self::Removed | Self::RemovedRecordAmbiguous(_) => true,
            Self::MintRefused(_) | Self::MintAmbiguous(_) | Self::RemovalFailed(_) => false,
        }
    }
}

/// §5.1's only automatic deletion path, end to end for one checkout.
///
/// The whole sequence runs with the custodian ALIVE, which means both custody cells are held from
/// before the CAS until after the tombstone. That is stronger than the gate's own removal window:
/// while it runs, every deletion-side caller takes the publication cell with the refusing acquirer
/// and fails closed, and no other writer can transition this record. It cannot deadlock — neither
/// `remove_v2` nor anything it calls takes a custody cell — and it is the same shape
/// `materialize_under_custody` already uses to hold the cells across `add_under_custody`.
///
/// Ordering, and why each step is where it is:
///
/// 1. **Preflight the provider capability before any record effect.** A provider on the refusing
///    `remove_v2` default would otherwise leave a durable `DeleteAuthorized` for a removal that
///    could never have started — recovery-owned forever. Same defect shape as 2b2's repair R4.
/// 2. **CAS + mint**, under the cells, off the async executor.
/// 3. **Revalidate**, on the caller's thread with NO await between it and the provider call, so
///    §5.1's "immediately before Git removal" is program order and not an aspiration. It is four
///    `openat`+`fstat` calls; the same blocking-work argument the deletion gate's own record probe
///    makes a few lines below applies verbatim.
/// 4. **`remove_v2`**, which re-checks §5.1's post-conditions (registration absent, target absent).
/// 5. **Tombstone only on a verified removal.** An `Err` from step 4 means "the checkout may still
///    be there", so no `Removed` may be written over it — that is P7's post-condition-disagreement
///    boundary, and it is enforced by the shape of the code, not by a message check.
pub(super) async fn authorize_and_remove_checkout(
    provider: &Arc<dyn WorktreeProvider>,
    entry: &WtEntry,
    #[cfg(test)] removal_tombstone_parent_sync_fault: Arc<AtomicUsize>,
) -> CapabilityRemovalV1 {
    if entry.custody != WtCustodyV1::Protected {
        return CapabilityRemovalV1::MintRefused("checkout is not under R2f1b custody".to_string());
    }
    let Some(protection) = entry.protection.clone() else {
        // Protected by the discriminator, but the materialization evidence a capability is bound
        // to was never captured. Refusing is the only honest answer — the same fail-closed shape
        // the preservation barrier takes for a missing claim, and for the same reason: an
        // authority minted over identities we never observed authorizes a removal of whatever now
        // occupies those paths.
        return CapabilityRemovalV1::MintRefused(
            "no retained materialization identities for this checkout".to_string(),
        );
    };
    let Some(worktree_root) = Path::new(&entry.worktree_path)
        .parent()
        .map(Path::to_path_buf)
    else {
        return CapabilityRemovalV1::MintRefused(format!(
            "worktree path has no enclosing root: {}",
            entry.worktree_path
        ));
    };
    if !provider.supports_capability_removal() {
        return CapabilityRemovalV1::MintRefused(
            "worktree provider does not implement the R2f1b capability removal".to_string(),
        );
    }

    let worktree_path = entry.worktree_path.clone();
    let canonical_source = entry.canonical_source.clone();
    let minted = tokio::task::spawn_blocking({
        let worktree_path = worktree_path.clone();
        let canonical_source = canonical_source.clone();
        let binding = protection.binding.clone();
        let identities = protection.identities.clone();
        move || -> (Option<WorktreeCustodianV1>, DeletionAuthorizationV1) {
            let custodian =
                match WorktreeCustodianV1::enter(&worktree_root, &worktree_path, binding) {
                    Ok(custodian) => custodian,
                    Err(CustodyWriteRefusalV1::Ambiguous(detail)) => {
                        return (None, DeletionAuthorizationV1::Ambiguous(detail))
                    }
                    Err(other) => {
                        return (None, DeletionAuthorizationV1::Refused(other.to_string()))
                    }
                };
            let authorization = custodian.authorize_deletion(&canonical_source, &identities);
            (Some(custodian), authorization)
        }
    })
    .await;
    let (custodian, authorization) = match minted {
        Ok(minted) => minted,
        Err(error) => {
            return CapabilityRemovalV1::MintRefused(format!(
                "deletion authorization task failed: {error}"
            ))
        }
    };
    let capability = match authorization {
        DeletionAuthorizationV1::Authorized(capability) => capability,
        DeletionAuthorizationV1::Ambiguous(detail) => {
            return CapabilityRemovalV1::MintAmbiguous(detail)
        }
        DeletionAuthorizationV1::Refused(detail) => {
            return CapabilityRemovalV1::MintRefused(detail)
        }
    };
    let Some(custodian) = custodian else {
        return CapabilityRemovalV1::MintRefused(
            "a capability was minted without a custodian".to_string(),
        );
    };

    #[cfg(test)]
    if removal_tombstone_parent_sync_fault.swap(0, Ordering::SeqCst) != 0 {
        custodian.pinned_root().fail_sync_on_nth_call_for_test(1);
    }

    // NO AWAIT between here and the provider call: this is §5.1's "revalidates ... immediately
    // before Git removal".
    let authorized = match capability.revalidate_for_removal() {
        Ok(authorized) => authorized,
        Err(detail) => return CapabilityRemovalV1::RemovalFailed(detail),
    };
    if let Err(error) = provider.remove_v2(authorized).await {
        return CapabilityRemovalV1::RemovalFailed(format!("{error:?}"));
    }

    let recorded =
        tokio::task::spawn_blocking(move || custodian.record_removed(&protection.identities)).await;
    match recorded {
        Ok(RemovalRecordV1::Recorded) => CapabilityRemovalV1::Removed,
        Ok(RemovalRecordV1::Ambiguous(detail)) => {
            CapabilityRemovalV1::RemovedRecordAmbiguous(detail)
        }
        // The checkout IS gone — `remove_v2` proved target and registration absence — so this is
        // not a `RemovalFailed`. What is unknown is only whether the tombstone landed, and both
        // candidate records are truthful about an absent checkout.
        Ok(RemovalRecordV1::Refused(detail)) => CapabilityRemovalV1::RemovedRecordAmbiguous(detail),
        Err(error) => CapabilityRemovalV1::RemovedRecordAmbiguous(format!(
            "removal tombstone task failed: {error}"
        )),
    }
}

/// The DURABLE checkout disposition, re-derived from the record on disk (slice 2c2, P5).
///
/// **The defect this closes (2c1 review, opus W3, made binding on this slice).** A session's
/// disposition lives in its cleanup cell, and the reporter EVICTS that cell the moment a flight
/// reports `Ok` — which a gate refusal does. A later flight therefore starts from `Reclaim` and
/// reports `Retained` for a checkout whose record says `Preserved`. Once the cell is gone the
/// record is the authority, so every flight re-derives from it and takes the stronger of the two.
///
/// It returns `Preserve` for all three preserving states, prepared included: a stranded
/// `PreservationPrepared` is a preservation in progress (2c1 repair RA resumes it), and treating
/// it as anything else would let a mint request run against a checkout somebody is preserving.
pub(super) fn durable_checkout_disposition(
    worktree_path: &str,
) -> (CheckoutDispositionV1, Option<WorktreeCustodyStateKindV1>) {
    let state = probe_custody_record_state(worktree_path);
    let disposition = match state {
        Some(kind) if kind.is_preserving() => CheckoutDispositionV1::Preserve,
        // No answer, or a state that asserts no preservation. `Reclaim` here means "this read adds
        // no knowledge" — it is the identity of the `max` below, never a downgrade: the caller
        // takes the STRONGER of this and the cell's own disposition.
        _ => CheckoutDispositionV1::Reclaim,
    };
    (disposition, state)
}

/// Map a custody write refusal onto the backend's error vocabulary.
///
/// An AMBIGUOUS publication is deliberately reported as a configure failure, not swallowed: the
/// record may or may not carry the new state, so the configure cannot be attested. It is not a
/// licence to delete anything — the checkout's protection is the record on disk, which the
/// deletion gate reads independently of this return value.
pub(super) fn custody_write_error(refusal: CustodyWriteRefusalV1) -> BridgeError {
    BridgeError::ConfigInvalid {
        reason: format!("R2f1b custody transition: {refusal}"),
    }
}

pub(super) fn wall_clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// What a cleanup request wants done with the CHECKOUT, as opposed to how hard it tears down the
/// session (that is [`CleanupStrength`]).
///
/// **The join key defect this closes (R-8 / risk R-7, prospective until this slice).** Before 2c1
/// the single-flight join key was `(session cell, strength ordering)` and nothing else, because
/// both strengths reached the same unconditional removal — so there was no second axis to get
/// wrong. The moment a preservation request exists, an equal-strength request of the OTHER
/// disposition would join the in-flight one and be handed its report: a preserve request could be
/// told "done" by a flight that removed the checkout, and a reclaim request could be told "done"
/// by a flight that deliberately kept it.
///
/// `Ord` is the monotonic rule: `Preserve` dominates. Once a session's checkout disposition is
/// preservation, no later request downgrades it (§5.1: "once a preserved claim exists, only
/// R2f2's explicit local retain/archive/delete disposition can clear it; no later healthy
/// projection or TTL can mint deletion authority").
/// **The `Ord` is the whole safety property, and slice 2c2's third variant is placed inside it
/// deliberately.** `Reclaim < DeleteAuthorized < Preserve`. Design note 2 of the 2c1 handoff
/// anticipated exactly this variant and warned that enum equality across generations becomes
/// accidentally true once a third disposition exists, which is why the epoch is carried on the
/// flight slot and re-checked at the mint (P5).
///
/// `Preserve` dominating `DeleteAuthorized` is §5.1's monotonicity in the in-memory half: a
/// workflow-level mint REQUEST cannot lower a checkout whose disposition is already preservation,
/// because `raise_checkout_disposition` only ever moves upward — so the flight that would mint is
/// never even started for a preserved checkout. The durable half is independent and redundant:
/// `WorktreeCustodianV1::authorize_deletion` refuses from every from-state but `LiveProtected`.
/// Two mechanisms, either one sufficient.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(super) enum CheckoutDispositionV1 {
    /// The ordinary teardown request: remove the checkout if — and only if — the fail-closed
    /// deletion gate authorizes it. This is every pre-2c1 caller, unchanged.
    #[default]
    Reclaim,
    /// §5.1's globally-healthy workflow outcome (slice 2c2): the flight may mint a
    /// `DeletionCapabilityV1` and consume it. Raised ONLY by
    /// `settle_workflow_checkout_v1(GloballyHealthy)`; no context-free caller can reach it.
    DeleteAuthorized,
    /// §5.1's non-success exit: preserve the checkout durably, and never remove it.
    Preserve,
}

/// What a cleanup flight actually did with the checkout.
///
/// **This is the typed retained/refused disposition the 2b1 dual-review ledger made binding on
/// 2c1 (sol-1 / D-1).** Until it existed, a gate refusal returned a bare `Ok` and every caller in
/// the R-11 fan-in read it as "the checkout is gone". `Removed` and
/// `RemovedRecordAmbiguous` are the only arms that mean that; the latter never asserts a durable
/// tombstone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CheckoutCleanupDispositionV1 {
    /// No mapped checkout for this session; there was nothing to dispose of.
    NotNeeded,
    /// The checkout was removed and its sidecar cleared — the pre-2c1 meaning of a clean report.
    Removed,
    /// The checkout is gone, but syncing the `Removed` tombstone to its parent was ambiguous.
    /// The map can be cleared; only durable-record evidence remains unknown.
    RemovedRecordAmbiguous(String),
    /// A removal was authorized and did not complete. The flight's `result` carries the error.
    RemovalFailed,
    /// Deliberately retained: the fail-closed deletion gate refused on custody evidence, or could
    /// not read durable truth. NOT a clean completion, and never to be projected as one.
    Retained,
    /// Deliberately retained AND durably preserved by this slice's §5.1 barrier.
    Preserved,
}

impl CheckoutCleanupDispositionV1 {
    pub(super) fn backend_disposition(&self) -> BackendCleanupDispositionV1 {
        match self {
            Self::NotNeeded | Self::Removed => BackendCleanupDispositionV1::Complete,
            Self::Retained => BackendCleanupDispositionV1::Retained,
            Self::Preserved => BackendCleanupDispositionV1::Preserved,
            Self::RemovedRecordAmbiguous(_) | Self::RemovalFailed => {
                BackendCleanupDispositionV1::Unknown
            }
        }
    }

    /// The static teardown transition code this disposition publishes on a successful flight.
    ///
    /// A distinct code rather than a distinct `PhaseStatus`: the session teardown genuinely did
    /// complete (the gate's refusal is scoped to the checkout, and a real inner failure is still
    /// reported as `Failed`), so `PhaseStatus::Skipped` would assert that no teardown happened,
    /// which is false. What was skipped is the checkout removal, and that is what the code names.
    pub(super) fn completed_code(self, strength: CleanupStrength) -> &'static str {
        match self {
            Self::NotNeeded | Self::Removed | Self::RemovalFailed => strength.transition_codes().1,
            Self::RemovedRecordAmbiguous(_) => "worktree.teardown.removed_record_ambiguous",
            Self::Retained => "worktree.teardown.retained",
            Self::Preserved => "worktree.teardown.preserved",
        }
    }
}

/// One cleanup flight's answer: the teardown result AND what became of the checkout.
#[derive(Clone, Debug)]
pub(super) struct CleanupReportV1 {
    pub(super) result: Result<BackendCleanupDispositionV1, BridgeError>,
    pub(super) checkout: CheckoutCleanupDispositionV1,
}

impl CleanupReportV1 {
    pub(super) fn ok(checkout: CheckoutCleanupDispositionV1) -> Self {
        Self::settled(checkout, BackendCleanupDispositionV1::Complete, None)
    }

    pub(super) fn settled(
        checkout: CheckoutCleanupDispositionV1,
        inner: BackendCleanupDispositionV1,
        error: Option<BridgeError>,
    ) -> Self {
        let result = match error {
            Some(error) => Err(error),
            None => Ok(inner.combine(checkout.backend_disposition())),
        };
        Self { result, checkout }
    }

    pub(super) fn is_ok(&self) -> bool {
        self.result.is_ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CleanupStrength {
    Forget,
    Release,
}

impl CleanupStrength {
    pub(super) fn transition_codes(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Forget => (
                "worktree.teardown.forget",
                "worktree.teardown.forgotten",
                "worktree.teardown.forget_failed",
            ),
            Self::Release => (
                "worktree.teardown.release",
                "worktree.teardown.released",
                "worktree.teardown.release_failed",
            ),
        }
    }
}

#[derive(Default)]
pub(super) struct CleanupCellState {
    pub(super) inner_strength: Option<CleanupStrength>,
    pub(super) inner_disposition: BackendCleanupDispositionV1,
    pub(super) provider_removed: bool,
    pub(super) sidecar_removed: bool,
    pub(super) entry: Option<WtEntry>,
}

pub(super) struct CleanupCell {
    pub(super) state: Mutex<CleanupCellState>,
    pub(super) flight: StdMutex<Option<CleanupFlightSlot>>,
    pub(super) lifecycle: StdMutex<CleanupLifecycle>,
    /// Serializes a preservation raise with the deletion generation validation and its subsequent
    /// `LiveProtected -> DeleteAuthorized` mint. The lifecycle mutex alone cannot do that: it is
    /// intentionally released before the async custody-cell admission, leaving a preserve writer
    /// able to change the epoch in the old check-to-CAS window.
    pub(super) deletion_admission: Mutex<()>,
    #[cfg(test)]
    pub(super) deletion_admission_barrier: Arc<DeletionAdmissionBarrier>,
    #[cfg(test)]
    pub(super) removal_projection_barrier: Arc<DeletionAdmissionBarrier>,
    pub(super) configure_settled: Notify,
}

pub(super) struct CleanupFlightSlot {
    pub(super) id: u64,
    pub(super) strength: CleanupStrength,
    /// The checkout disposition this flight is serving. Half of the join key (slice 2c1, P3).
    pub(super) disposition: CheckoutDispositionV1,
    /// The monotonic identity of that disposition, minted from the backend-wide counter the
    /// instant the cell's disposition last CHANGED. Redundant with `disposition` today by
    /// construction — only a strict upgrade mints a new epoch — and kept anyway so the invariant
    /// "a flight serves exactly the disposition generation it was started for" is asserted rather
    /// than inferred, and so a future third disposition cannot make equality accidental.
    pub(super) disposition_epoch: u64,
    pub(super) report: CleanupReportReceiver,
    #[cfg(test)]
    pub(super) joined_waiters: u64,
}

pub(super) type CleanupReportReceiver = watch::Receiver<Option<CleanupReportV1>>;
pub(super) type CleanupFlightHandle = (CleanupStrength, CleanupReportReceiver);

#[derive(Default)]
pub(super) struct CleanupLifecycle {
    pub(super) configuring: u64,
    pub(super) active_configures: HashSet<u64>,
    pub(super) configured: bool,
    pub(super) cleanup_started: bool,
    pub(super) failed_configure_cleanup_pending: bool,
    /// The cell's monotonic checkout disposition and its epoch (slice 2c1, P3).
    ///
    /// It lives in the LIFECYCLE mutex, not in `CleanupCellState`, because the join decision is
    /// made in `start_or_join_cleanup`, which is deliberately synchronous — it publishes the
    /// flight before the caller's first await so that dropping the report receiver detaches
    /// rather than cancels. `CleanupCellState` is behind an async mutex and is unreachable there.
    pub(super) checkout_disposition: CheckoutDispositionV1,
    pub(super) disposition_epoch: u64,
    /// Why preservation was requested, retained so the flight-side barrier can RETRY a
    /// preservation whose first attempt was ambiguous or refused, with the caller's original
    /// trigger rather than a guess.
    pub(super) preservation_reason: Option<crate::custody::PreservationReasonV1>,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct DeletionAdmissionBarrier {
    pub(super) armed: AtomicBool,
    pub(super) checked: Notify,
    pub(super) proceed: Notify,
}
pub(super) struct ConfigureAdmission<'a> {
    pub(super) owner: &'a WorktreeBackend,
    pub(super) count: &'a AtomicU64,
    pub(super) notify: &'a Notify,
    pub(super) id: u64,
    pub(super) session: String,
    pub(super) session_id: SessionId,
    pub(super) cell: Arc<CleanupCell>,
    pub(super) cells: Arc<StdMutex<HashMap<String, Arc<CleanupCell>>>>,
    pub(super) cleanup_on_drop: bool,
}

impl Drop for ConfigureAdmission<'_> {
    fn drop(&mut self) {
        let (remove_configure_only_cell, start_cleanup) = {
            let mut lifecycle = self
                .cell
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let start_cleanup = self.cleanup_on_drop && !lifecycle.configured;
            if start_cleanup {
                lifecycle.failed_configure_cleanup_pending = true;
            }
            lifecycle.configuring = lifecycle
                .configuring
                .checked_sub(1)
                .expect("configure admission count is balanced");
            assert!(
                lifecycle.active_configures.remove(&self.id),
                "configure admission identity is balanced"
            );
            self.cell.configure_settled.notify_waiters();
            (
                !lifecycle.configured
                    && lifecycle.configuring == 0
                    && !lifecycle.cleanup_started
                    && !lifecycle.failed_configure_cleanup_pending,
                start_cleanup,
            )
        };
        if remove_configure_only_cell {
            let mut cells = self.cells.lock().unwrap_or_else(|error| error.into_inner());
            if cells
                .get(&self.session)
                .is_some_and(|current| Arc::ptr_eq(current, &self.cell))
            {
                let lifecycle = self
                    .cell
                    .lifecycle
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if !lifecycle.configured
                    && lifecycle.configuring == 0
                    && !lifecycle.cleanup_started
                    && !lifecycle.failed_configure_cleanup_pending
                {
                    cells.remove(&self.session);
                }
            }
        }
        self.count.fetch_sub(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        if start_cleanup {
            // Reservation publication arms this synchronous fallback before
            // provider/sidecar/inner awaits. Dropping the returned receiver
            // detaches from the observer-free flight; its reporter retains
            // exact failed-configure retry ownership.
            let _ =
                self.owner
                    .start_or_join_cleanup(&self.session_id, CleanupStrength::Release, true);
        }
    }
}

impl ConfigureAdmission<'_> {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn retain_for_session(&mut self) {
        self.cell
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .configured = true;
        self.cleanup_on_drop = false;
    }

    pub(super) fn retain_failed_configure_cleanup(&mut self) {
        self.cell
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .failed_configure_cleanup_pending = true;
        self.cleanup_on_drop = true;
    }

    pub(super) fn arm_cleanup_on_drop(&mut self) {
        self.cleanup_on_drop = true;
    }
}

impl CleanupCell {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(CleanupCellState::default()),
            flight: StdMutex::new(None),
            lifecycle: StdMutex::new(CleanupLifecycle::default()),
            #[cfg(test)]
            deletion_admission_barrier: Arc::new(DeletionAdmissionBarrier::default()),
            #[cfg(test)]
            removal_projection_barrier: Arc::new(DeletionAdmissionBarrier::default()),
            deletion_admission: Mutex::new(()),
            configure_settled: Notify::new(),
        }
    }

    #[cfg(test)]
    pub(super) async fn pause_deletion_mint_for_test(&self) {
        if self
            .deletion_admission_barrier
            .armed
            .swap(false, Ordering::SeqCst)
        {
            self.deletion_admission_barrier.checked.notify_one();
            self.deletion_admission_barrier.proceed.notified().await;
        }
    }

    // 3s repair R1: pauses AFTER the removal + tombstone, BEFORE the map projection — the window
    // both review lenses named. Discriminates the deletion-admission guard's scope: with the guard
    // held across the projection a queued preservation writer stays blocked here; with the old
    // block-scoped guard it would run against the stale map entry.
    #[cfg(test)]
    pub(super) async fn pause_removal_projection_for_test(&self) {
        if self
            .removal_projection_barrier
            .armed
            .swap(false, Ordering::SeqCst)
        {
            self.removal_projection_barrier.checked.notify_one();
            self.removal_projection_barrier.proceed.notified().await;
        }
    }
}
