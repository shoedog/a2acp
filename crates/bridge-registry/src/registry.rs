// Agent registry — implemented in Task 3 (resolve), Task 4 (apply), Task 5 (retirement).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex as SyncMutex, OnceLock, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use futures::future::BoxFuture;
use tokio::sync::{Mutex, Notify, OnceCell};

use bridge_core::diagnostics::{
    DiagnosticEvent, DiagnosticRedactor, NoopDiagnosticObserver, PersistedPhaseTransition,
    PersistedPhaseTransitionInput, PhaseStatus,
};
use bridge_core::domain::{AgentEntry, AgentKind, RegistrySnapshot};
use bridge_core::error::BridgeError;
use bridge_core::ids::AgentId;
use bridge_core::ports::{
    AgentBackend, AgentRegistry, BoundEntryUseV1, DiagnosticObserver, EntryUseTokenV1, Lease,
    Resolved,
};

/// Factory that lazily spawns a backend for a slot's entry. Injected so the
/// registry stays adapter-agnostic (real impl wires the ACP adapter; tests fake it).
pub type SpawnFn = Arc<
    dyn Fn(Arc<AgentEntry>) -> BoxFuture<'static, Result<Arc<dyn AgentBackend>, BridgeError>>
        + Send
        + Sync,
>;

/// Observer-aware lazy backend factory. The operation observer is passed only
/// to the winning `OnceCell` initializer and is never cached with the backend.
pub type ObservedSpawnFn = Arc<
    dyn Fn(
            Arc<AgentEntry>,
            Arc<dyn DiagnosticObserver>,
        ) -> BoxFuture<'static, Result<Arc<dyn AgentBackend>, BridgeError>>
        + Send
        + Sync,
>;

/// Bound-aware lazy backend factory. The persisted provider effect is supplied only when
/// process-start delivery is part of V2 identity (currently host/sandbox ACP with Codex- or
/// Kiro-native MCP). Existing constructors remain source-compatible through `ObservedSpawnFn`;
/// production V2 wiring opts into this factory explicitly.
pub type BoundObservedSpawnFn = Arc<
    dyn Fn(
            Arc<AgentEntry>,
            Option<Arc<bridge_core::execution_policy::BoundProviderEffectV1>>,
            Arc<dyn DiagnosticObserver>,
        ) -> BoxFuture<'static, Result<Arc<dyn AgentBackend>, BridgeError>>
        + Send
        + Sync,
>;

/// Default grace before a lease-draining retirement task force-retires a backend
/// whose leases never reach zero (e.g. a stuck in-flight prompt). [spec §7]
pub(crate) const DEFAULT_RETIRE_GRACE: Duration = Duration::from_secs(30);
/// Retry invalidation swaps in a fresh slot immediately, but the old slot may
/// still be serving a sibling workflow node. Keep the normal lease-drain-first
/// behavior and use a long force deadline only as a leaked-lease backstop.
const INVALIDATE_RETIRE_GRACE: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundBackendScope {
    SharedSessionScoped,
    EffectKeyedProcess,
}

pub(crate) struct KeyedBackendCell {
    pub backend: OnceCell<Arc<dyn AgentBackend>>,
    pub retirement_finished: AtomicBool,
    pub retire_claimed: AtomicBool,
}

impl KeyedBackendCell {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            backend: OnceCell::new(),
            retirement_finished: AtomicBool::new(false),
            retire_claimed: AtomicBool::new(false),
        })
    }
}

type BoundBackendCell = Arc<KeyedBackendCell>;
type BoundBackendMap = HashMap<String, BoundBackendCell>;

fn bound_backend_scope(
    entry: &AgentEntry,
    delivery: &bridge_core::execution_policy::BoundMcpDeliveryPayloadV1,
) -> Result<BoundBackendScope, BridgeError> {
    use bridge_core::execution_policy::BoundMcpDeliveryPayloadV1 as Payload;
    use bridge_core::mcp::McpDelivery;

    let channel_matches = matches!(
        (entry.mcp_delivery, delivery),
        (McpDelivery::Acp, Payload::Acp(_))
            | (McpDelivery::CodexNative, Payload::CodexNative(_))
            | (McpDelivery::KiroNative, Payload::KiroNative { .. })
    );
    if !channel_matches {
        return Err(BridgeError::ConfigMismatch {
            field: "bound_mcp_delivery",
        });
    }

    Ok(match (entry.kind, entry.mcp_delivery) {
        (AgentKind::Acp, McpDelivery::Acp) => BoundBackendScope::SharedSessionScoped,
        (AgentKind::Acp, McpDelivery::CodexNative | McpDelivery::KiroNative) => {
            BoundBackendScope::EffectKeyedProcess
        }
        (AgentKind::Api, McpDelivery::Acp)
        | (AgentKind::Api, McpDelivery::CodexNative)
        | (AgentKind::Api, McpDelivery::KiroNative)
        | (AgentKind::ContainerRw, McpDelivery::Acp)
        | (AgentKind::ContainerRw, McpDelivery::CodexNative)
        | (AgentKind::ContainerRw, McpDelivery::KiroNative) => {
            BoundBackendScope::SharedSessionScoped
        }
    })
}

/// One registry slot: the (swappable) entry config, the lazily-spawned backend,
/// a retired flag (set by reconcile in T4/T5), the active-lease counter, and a
/// lease-drop wakeup so the T5 retirement task can drain without polling.
pub(crate) struct Slot {
    pub entry: ArcSwap<AgentEntry>,
    pub backend: OnceCell<Arc<dyn AgentBackend>>,
    /// Process-start native MCP delivery is immutable for a child. Partition those children by
    /// the complete frozen provider-effect digest so two effective cwds can never alias.
    pub bound_backends: SyncMutex<BoundBackendMap>,
    pub retired: Arc<AtomicBool>,
    /// Set by `spawn_retirement` once its drain loop has finished waiting for leases.
    /// Paired with `backend_retire_claimed` and a `SeqCst` fence so every initialized backend is
    /// retired exactly once: never while leased (unless grace expired), never leaked on late
    /// initialization, and never double-retired by a racing resolver.
    pub retirement_finished: Arc<AtomicBool>,
    pub backend_retire_claimed: Arc<AtomicBool>,
    pub leases: Arc<AtomicUsize>,
    /// Notified on every lease drop so the detached retirement task wakes the
    /// instant `leases` reaches zero (no sleep-polling).
    pub lease_notify: Arc<Notify>,
    /// Monotonic count of lease acquisitions, bumped AFTER `leases`. The idle watcher compares it
    /// across its whole window, so an acquire-and-drop round trip can never go unnoticed.
    pub lease_acquisitions: Arc<AtomicU64>,
    /// The idle watcher's claim (see [`Slot::claim_idle`]); a resolve/bind that takes its lease
    /// and then observes it backs off instead of using the slot.
    pub idle_retiring: AtomicBool,
    /// This slot instance's idle-retirement watcher, started at most once (after the first
    /// backend spawn) when the registry has a non-zero idle TTL.
    pub idle_watch: OnceLock<tokio::task::JoinHandle<()>>,
}

impl Slot {
    #[cfg(test)]
    fn new(entry: AgentEntry) -> Arc<Self> {
        Self::new_arc(Arc::new(entry))
    }

    fn new_arc(entry: Arc<AgentEntry>) -> Arc<Self> {
        Arc::new(Self {
            entry: ArcSwap::from(entry),
            backend: OnceCell::new(),
            bound_backends: SyncMutex::new(HashMap::new()),
            retired: Arc::new(AtomicBool::new(false)),
            retirement_finished: Arc::new(AtomicBool::new(false)),
            backend_retire_claimed: Arc::new(AtomicBool::new(false)),
            leases: Arc::new(AtomicUsize::new(0)),
            lease_notify: Arc::new(Notify::new()),
            lease_acquisitions: Arc::new(AtomicU64::new(0)),
            idle_retiring: AtomicBool::new(false),
            idle_watch: OnceLock::new(),
        })
    }

    /// Idle-retirement claim, made under `write_lock`. Sets `idle_retiring`, THEN re-reads the
    /// lease count and acquisition epoch; a lease taker bumps both, THEN reads the claim. Under
    /// SeqCst at least one side sees the other: either this withdraws the claim and returns `false`
    /// (a lease is held, or one was taken since `epoch` was read, so the clock restarts), or every
    /// later taker observes the claim and backs off.
    fn claim_idle(&self, epoch: u64) -> bool {
        self.idle_retiring.store(true, SeqCst);
        if self.leases.load(SeqCst) == 0 && self.lease_acquisitions.load(SeqCst) == epoch {
            return true;
        }
        self.idle_retiring.store(false, SeqCst);
        false
    }
}

/// Pause points inside the idle-retirement critical section (under `write_lock`). Tests park the
/// watcher here to drive resolvers through each interleaving in a known order; a no-op otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdleSeam {
    BeforeClaim,
    AfterClaim,
}

#[cfg(test)]
type IdleSeamHook = Arc<dyn Fn(IdleSeam) -> BoxFuture<'static, ()> + Send + Sync>;

/// What a detached idle watcher needs to retire its slot. The slot and registry handles are weak,
/// so a dropped registry (or slot) ends the watcher instead of being kept alive by it.
struct IdleWatch {
    slot: Weak<Slot>,
    leases: Arc<AtomicUsize>,
    lease_notify: Arc<Notify>,
    lease_acquisitions: Arc<AtomicU64>,
    retired: Arc<AtomicBool>,
    state: Weak<ArcSwap<State>>,
    write_lock: Weak<Mutex<()>>,
    ttl: Duration,
    grace: Duration,
    #[cfg(test)]
    seam_hook: Option<IdleSeamHook>,
}

impl IdleWatch {
    async fn pause_at(&self, seam: IdleSeam) {
        #[cfg(test)]
        if let Some(hook) = &self.seam_hook {
            hook(seam).await;
        }
        #[cfg(not(test))]
        let _ = seam;
    }
}

/// Immutable-by-swap registry state: generation, slots, entries, default id, and billing table.
/// Published in one `ArcSwap::store` so every reader observes a consistent snapshot (Issue #212).
pub(crate) struct State {
    pub generation: u64,
    pub slots: HashMap<AgentId, Arc<Slot>>,
    pub entries: HashMap<AgentId, Arc<AgentEntry>>,
    pub default: AgentId,
    pub billing_identities: Arc<[bridge_core::routing::BillingIdentityV1]>,
}

/// RAII lease: increments a slot's active count on construction, decrements on
/// drop AND notifies the slot's lease-drop waiters so a draining retirement task
/// wakes the moment the count could reach zero.
struct LeaseGuard {
    count: Arc<AtomicUsize>,
    notify: Arc<Notify>,
    retired: Arc<AtomicBool>,
    slot_identity: usize,
}
impl LeaseGuard {
    /// Count the lease, THEN bump the acquisition epoch (the order [`Slot::claim_idle`] relies on).
    fn acquire(slot: &Arc<Slot>) -> Self {
        slot.leases.fetch_add(1, SeqCst);
        slot.lease_acquisitions.fetch_add(1, SeqCst);
        Self {
            count: slot.leases.clone(),
            notify: slot.lease_notify.clone(),
            retired: slot.retired.clone(),
            slot_identity: Arc::as_ptr(slot) as usize,
        }
    }
}
impl Drop for LeaseGuard {
    fn drop(&mut self) {
        // Decrement BEFORE notifying so a woken drain task observes the new count.
        self.count.fetch_sub(1, SeqCst);
        self.notify.notify_waiters();
    }
}
impl Lease for LeaseGuard {
    fn is_retired(&self) -> bool {
        self.retired.load(SeqCst)
    }

    fn slot_identity(&self) -> Option<usize> {
        Some(self.slot_identity)
    }
}

/// Runtime-mutable agent registry: lazy-spawns backends and hands out leases.
pub struct Registry {
    /// Shared (weakly) with idle watchers so they can swap their slot out under `write_lock`.
    state: Arc<ArcSwap<State>>,
    spawn: BoundObservedSpawnFn,
    bound_aware_spawn: bool,
    write_lock: Arc<Mutex<()>>,
    /// Grace deadline for the lease-draining retirement task: if a retired slot's
    /// leases don't reach zero within this window, the backend is force-retired.
    grace: Duration,
    /// How long a spawned slot's leases must stay at zero before its backend process(es) are
    /// retired and the slot is replaced by a cold one. `Duration::ZERO` disables idle retirement.
    idle_ttl: Duration,
    /// Process-local discriminator for opaque bound-use tokens. This is not durable identity;
    /// it only makes diagnostics and accidental token substitution easier to distinguish.
    next_bound_use: AtomicU64,
    #[cfg(test)]
    idle_seam_hook: Option<IdleSeamHook>,
}

/// Shared snapshot validation: rejects duplicate ids, disallowed cmds, and a
/// default that isn't present in `entries`. Used at boot (`new`) and reconcile
/// (`apply`, Task 4) so malformed config fails loudly. [spec §7]
/// S3/S5/S6 sandbox invariants shared by the `Acp` (`:ro`) and `ContainerRw` (`:rw`) arms.
/// S4 (the `:rw` policy) is per-kind and stays in the arms (Acp rejects; ContainerRw permits).
fn validate_sandbox(
    sb: &bridge_core::domain::SandboxConfig,
    allowed_cmds: &[String],
) -> Result<(), BridgeError> {
    bridge_core::sandbox::validate_sandbox_declarations(sb).map_err(|reason| {
        BridgeError::ConfigInvalid {
            reason: format!("invalid sandbox declaration: {reason}"),
        }
    })?;
    // S3: allowlist the RESOLVED RUNTIME (NOT the inner cli, which runs contained).
    let runtime = sb.runtime();
    if !allowed_cmds.iter().any(|c| c == runtime) {
        return Err(BridgeError::ConfigInvalid {
            reason: format!("sandbox runtime not allowed: {runtime}"),
        });
    }
    // S5: mount must be an absolute/normalized path (reuses SessionCwd).
    let mount =
        bridge_core::SessionCwd::parse(&sb.mount).map_err(|_| BridgeError::ConfigInvalid {
            reason: format!("sandbox mount must be an absolute path: {}", sb.mount),
        })?;
    // S6: no parsed volume destination equal-to / nested-under `mount`. The same parser feeds static
    // evidence and composition, including anonymous absolute destinations such as `/cache`.
    for v in &sb.volumes {
        let declaration = bridge_core::sandbox::parse_sandbox_volume(v).map_err(|reason| {
            BridgeError::ConfigInvalid {
                reason: format!("invalid sandbox volume {v:?}: {reason}"),
            }
        })?;
        let d = bridge_core::SessionCwd::parse(declaration.destination()).map_err(|_| {
            BridgeError::ConfigInvalid {
                reason: format!("invalid sandbox volume destination in {v:?}"),
            }
        })?;
        if d.as_str() == mount.as_str() || d.is_under(&mount) {
            return Err(BridgeError::ConfigInvalid {
                reason: format!(
                    "sandbox volume dest {:?} is nested under the mount {:?}",
                    declaration.destination(),
                    sb.mount
                ),
            });
        }
    }
    Ok(())
}

pub(crate) fn validate(snap: &RegistrySnapshot) -> Result<(), BridgeError> {
    let mut seen = std::collections::HashSet::new();
    for e in &snap.entries {
        if !seen.insert(e.id.clone()) {
            return Err(BridgeError::ConfigInvalid {
                reason: format!("duplicate agent id: {}", e.id.as_str()),
            });
        }
        match e.kind {
            AgentKind::Acp => {
                let Some(cmd) = e.cmd.as_deref() else {
                    return Err(BridgeError::ConfigInvalid {
                        reason: format!("acp agent {} requires cmd", e.id.as_str()),
                    });
                };
                match &e.sandbox {
                    // Sandboxed: the bridge spawns the RUNTIME (docker/podman) wrapping the agent cli.
                    Some(sb) => {
                        // S4: :rw requires the container_rw kind (Slice B2). Acp-specific — the
                        // ContainerRw arm INVERTS this (permits rw); S3/S5/S6 are shared below.
                        if sb.access == bridge_core::domain::MountAccess::Rw {
                            return Err(BridgeError::ConfigInvalid {
                                reason: format!(
                                    "sandbox agent {} access=rw requires the container_rw kind (Slice B2)",
                                    e.id.as_str()
                                ),
                            });
                        }
                        validate_sandbox(sb, &snap.allowed_cmds)?;
                    }
                    // Raw (Slice A compat): the existing allowlist check on the spawned cmd.
                    None => {
                        if !snap.allowed_cmds.iter().any(|c| c == cmd) {
                            return Err(BridgeError::ConfigInvalid {
                                reason: format!("cmd not allowed: {cmd}"),
                            });
                        }
                    }
                }
            }
            AgentKind::Api => {
                if e.base_url.is_none() {
                    return Err(BridgeError::ConfigInvalid {
                        reason: format!("api agent {} requires base_url", e.id.as_str()),
                    });
                }
                if e.cmd.is_some() {
                    return Err(BridgeError::ConfigInvalid {
                        reason: format!("api agent {} must not set cmd", e.id.as_str()),
                    });
                }
                // S1: an api agent has no process to contain → must not declare a sandbox.
                if e.sandbox.is_some() {
                    return Err(BridgeError::ConfigInvalid {
                        reason: format!("api agent {} must not set sandbox", e.id.as_str()),
                    });
                }
            }
            AgentKind::ContainerRw => {
                // Write-capable per-turn container (Slice B2a). Requires cmd + sandbox; forbids
                // base_url; PERMITS access=rw (S4 inverted). S3/S5/S6 still apply.
                if e.cmd.is_none() {
                    return Err(BridgeError::ConfigInvalid {
                        reason: format!("container_rw agent {} requires cmd", e.id.as_str()),
                    });
                }
                if e.base_url.is_some() {
                    return Err(BridgeError::ConfigInvalid {
                        reason: format!("container_rw agent {} forbids base_url", e.id.as_str()),
                    });
                }
                let Some(sb) = &e.sandbox else {
                    return Err(BridgeError::ConfigInvalid {
                        reason: format!("container_rw agent {} requires sandbox", e.id.as_str()),
                    });
                };
                validate_sandbox(sb, &snap.allowed_cmds)?;
            }
        }
    }
    if !snap.entries.iter().any(|e| e.id == snap.default) {
        return Err(BridgeError::ConfigInvalid {
            reason: format!("default {} not in entries", snap.default.as_str()),
        });
    }
    Ok(())
}

impl Registry {
    /// Build a registry from a snapshot. Validates first → malformed config fails
    /// loudly at boot rather than at first resolve. [spec §7]
    pub fn new(snap: RegistrySnapshot, spawn: SpawnFn) -> Result<Self, BridgeError> {
        Self::with_grace(snap, spawn, DEFAULT_RETIRE_GRACE)
    }

    /// Build a registry whose winning lazy initializer receives the operation
    /// diagnostic observer. Production wiring uses this constructor.
    pub fn new_observed(
        snap: RegistrySnapshot,
        spawn: ObservedSpawnFn,
    ) -> Result<Self, BridgeError> {
        Self::with_grace_observed(snap, spawn, DEFAULT_RETIRE_GRACE)
    }

    /// Build a registry whose factory consumes the exact frozen provider effect for V2 native
    /// process-start delivery. Legacy resolutions call the same factory with `None`.
    pub fn new_bound_observed(
        snap: RegistrySnapshot,
        spawn: BoundObservedSpawnFn,
    ) -> Result<Self, BridgeError> {
        Self::with_grace_bound_observed(snap, spawn, DEFAULT_RETIRE_GRACE)
    }

    /// Like [`Registry::new`] but with an explicit lease-drain grace deadline.
    /// Tests use a short grace so the force-retire path is exercised quickly.
    pub fn with_grace(
        snap: RegistrySnapshot,
        spawn: SpawnFn,
        grace: Duration,
    ) -> Result<Self, BridgeError> {
        let observed: ObservedSpawnFn = Arc::new(move |entry, _observer| spawn(entry));
        Self::with_grace_observed(snap, observed, grace)
    }

    /// Observer-aware form of [`Registry::with_grace`].
    pub fn with_grace_observed(
        snap: RegistrySnapshot,
        spawn: ObservedSpawnFn,
        grace: Duration,
    ) -> Result<Self, BridgeError> {
        let compatibility: BoundObservedSpawnFn =
            Arc::new(move |entry, _effect, observer| spawn(entry, observer));
        Self::build(snap, compatibility, false, grace)
    }

    /// Bound-aware form with an explicit lease-drain grace, primarily for exact subslot tests.
    pub fn with_grace_bound_observed(
        snap: RegistrySnapshot,
        spawn: BoundObservedSpawnFn,
        grace: Duration,
    ) -> Result<Self, BridgeError> {
        Self::build(snap, spawn, true, grace)
    }

    fn build(
        snap: RegistrySnapshot,
        spawn: BoundObservedSpawnFn,
        bound_aware_spawn: bool,
        grace: Duration,
    ) -> Result<Self, BridgeError> {
        validate(&snap)?;
        let mut slots = HashMap::with_capacity(snap.entries.len());
        let mut entries = HashMap::with_capacity(snap.entries.len());
        for e in snap.entries {
            let id = e.id.clone();
            let entry = Arc::new(e);
            slots.insert(id.clone(), Slot::new_arc(Arc::clone(&entry)));
            entries.insert(id, entry);
        }
        Ok(Self {
            state: Arc::new(ArcSwap::from_pointee(State {
                generation: 0,
                slots,
                entries,
                default: snap.default,
                billing_identities: Arc::from(snap.billing_identities),
            })),
            spawn,
            bound_aware_spawn,
            write_lock: Arc::new(Mutex::new(())),
            grace,
            idle_ttl: Duration::ZERO,
            next_bound_use: AtomicU64::new(1),
            #[cfg(test)]
            idle_seam_hook: None,
        })
    }

    /// Retire a slot's lazily-spawned backend process(es) once its leases have stayed at zero for
    /// `ttl`, replacing it with a cold slot for the same entry (the next resolve respawns). Long-lived
    /// `serve` wires `[server] adapter_idle_ttl_secs` here; every constructor defaults to
    /// `Duration::ZERO`, which disables idle retirement.
    #[must_use]
    pub fn with_idle_ttl(mut self, ttl: Duration) -> Self {
        self.idle_ttl = ttl;
        self
    }

    async fn observe_resolve(
        observer: &Arc<dyn DiagnosticObserver>,
        status: PhaseStatus,
        code: Option<&'static str>,
    ) -> Result<(), BridgeError> {
        let transition = PersistedPhaseTransition::build(
            PersistedPhaseTransitionInput {
                phase: bridge_core::diagnostics::DiagnosticPhase::Resolve,
                status,
                at_ms: bridge_core::diagnostics::diagnostic_timestamp_ms(),
                operation: None,
                code: code.map(str::to_owned),
                auth: None,
            },
            &DiagnosticRedactor::default(),
        )
        .map_err(|_| BridgeError::InvalidStateTransition)?;
        let event = DiagnosticEvent::new(transition, None)
            .map_err(|_| BridgeError::InvalidStateTransition)?;
        observer.record(event).await
    }

    async fn resolve_with_observer(
        &self,
        id: &AgentId,
        observer: Arc<dyn DiagnosticObserver>,
        admitted: Option<&Arc<AgentEntry>>,
    ) -> Result<Resolved, BridgeError> {
        Self::observe_resolve(&observer, PhaseStatus::Started, None).await?;
        loop {
            // Clone the slot and entry Arcs from ONE immutable state snapshot so
            // config-only reloads cannot produce a torn pair, and drop the ArcSwap
            // Guard before any await (clippy: no Guard held across await).
            let pair = {
                let st = self.state.load();
                st.slots
                    .get(id)
                    .cloned()
                    .and_then(|slot| st.entries.get(id).cloned().map(|entry| (slot, entry)))
            };
            let Some((slot, entry_for_spawn)) = pair else {
                if admitted.is_some() {
                    return Err(BridgeError::ConfigMismatch {
                        field: "fallback entry",
                    });
                }
                Self::observe_resolve(&observer, PhaseStatus::Failed, Some("agent.unknown"))
                    .await?;
                return Err(BridgeError::UnknownAgent {
                    id: id.as_str().into(),
                });
            };

            // Only the closure actually selected by OnceCell marks this resolve
            // as the initializer. Concurrent waiters and later cache hits report
            // `backend.reused` to their own observer.
            let initialized_here = Arc::new(AtomicBool::new(false));
            let initialized_in_closure = initialized_here.clone();
            if admitted.is_some_and(|entry| !Arc::ptr_eq(entry, &entry_for_spawn)) {
                return Err(BridgeError::ConfigMismatch {
                    field: "fallback entry",
                });
            }
            let observer_for_spawn = observer.clone();
            let spawn_entry = Arc::clone(&entry_for_spawn);
            let backend = match slot
                .backend
                .get_or_try_init(|| {
                    initialized_in_closure.store(true, SeqCst);
                    (self.spawn)(spawn_entry, None, observer_for_spawn)
                })
                .await
            {
                Ok(backend) => backend.clone(),
                Err(error) => {
                    Self::observe_resolve(
                        &observer,
                        PhaseStatus::Failed,
                        Some("backend.initialize_failed"),
                    )
                    .await?;
                    return Err(error);
                }
            };

            // CRUX: take the lease (fetch_add) BEFORE checking `retired`. This closes
            // the window where a concurrent retirement could observe leases==0 between
            // our retired-check and our increment, and drain the backend out from under us.
            std::sync::atomic::fence(SeqCst);
            let lease = LeaseGuard::acquire(&slot);
            if slot.idle_retiring.load(SeqCst) {
                // The idle watcher claimed this slot after we loaded it. Its verdict is final once
                // the writer lock is free: swapped out (retired) or claim dropped (still live).
                drop(lease);
                drop(self.write_lock.lock().await);
                if slot.retired.load(SeqCst)
                    && slot.retirement_finished.load(SeqCst)
                    && !slot.backend_retire_claimed.swap(true, SeqCst)
                {
                    // Our spawn landed after the idle drain inspected the cell.
                    let _ = Self::retire_join_or_refuse(id, &backend).await;
                }
                continue;
            }
            if slot.retired.load(SeqCst) {
                drop(lease);
                // Do NOT eagerly retire `backend` while `spawn_retirement` is still draining
                // leases (a concurrent bound attempt or warm session may legitimately hold a
                // lease on this slot). Only clean up directly if `spawn_retirement` already
                // finished draining and did not claim retirement of this backend.
                if slot.retirement_finished.load(SeqCst)
                    && !slot.backend_retire_claimed.swap(true, SeqCst)
                {
                    let _ = Self::retire_join_or_refuse(id, &backend).await;
                }
                continue;
            }
            self.start_idle_watch(&slot);

            let code = (!initialized_here.load(SeqCst)).then_some("backend.reused");
            Self::observe_resolve(&observer, PhaseStatus::Completed, code).await?;
            let resolved_entry = admitted.cloned().unwrap_or_else(|| {
                let st = self.state.load();
                if st
                    .slots
                    .get(id)
                    .is_some_and(|live| Arc::ptr_eq(live, &slot))
                {
                    st.entries
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| Arc::clone(&entry_for_spawn))
                } else {
                    entry_for_spawn
                }
            });
            return Ok(Resolved {
                entry: resolved_entry,
                backend,
                lease: Box::new(lease),
            });
        }
    }

    async fn retire_join_or_refuse(
        agent: &AgentId,
        backend: &Arc<dyn AgentBackend>,
    ) -> Result<(), BridgeError> {
        if let Err(error) = backend.resource_flight_v1() {
            tracing::warn!(
                agent = agent.as_str(),
                failure_kind = "flight_refusal",
                "registry backend retirement refused"
            );
            return Err(error);
        }
        match backend.retire().await {
            Ok(()) => Ok(()),
            Err(error) => {
                tracing::warn!(
                    agent = agent.as_str(),
                    failure_kind = "retire_error",
                    "registry backend retirement failed"
                );
                Err(error)
            }
        }
    }

    /// Detached lease-draining retirement [spec §7]. The slot is already marked
    /// `retired` (blocks NEW leases via resolve's post-spawn re-check) and absent
    /// from the live map. This task awaits `leases == 0` — woken by the slot's
    /// `lease_notify` on each drop — or a grace deadline, then calls `retire()`.
    /// The slot `Arc` is moved in so it outlives the `apply` that spawned us.
    ///
    /// `retire()` may also be invoked by `resolve`'s race-loss path, so backends
    /// MUST treat repeat/concurrent `retire()` as idempotent.
    fn spawn_retirement(slot: Arc<Slot>, grace: Duration) {
        let agent = slot.entry.load().id.clone();
        // Wake this slot's idle watcher (if parked) so it observes `retired` and exits now.
        slot.lease_notify.notify_waiters();
        tokio::spawn(async move {
            Self::wait_for_slot_drain(&slot, grace).await;
            slot.retirement_finished.store(true, SeqCst);
            std::sync::atomic::fence(SeqCst);
            if let Some(b) = slot.backend.get() {
                if !slot.backend_retire_claimed.swap(true, SeqCst) {
                    let _ = Self::retire_join_or_refuse(&agent, b).await;
                }
            }
            let keyed: Vec<_> = slot
                .bound_backends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned()
                .collect();
            for cell in keyed {
                cell.retirement_finished.store(true, SeqCst);
                std::sync::atomic::fence(SeqCst);
                if let Some(backend) = cell.backend.get() {
                    if !cell.retire_claimed.swap(true, SeqCst) {
                        let _ = Self::retire_join_or_refuse(&agent, backend).await;
                    }
                }
            }
        });
    }

    async fn wait_for_slot_drain(slot: &Slot, grace: Duration) {
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            if slot.leases.load(SeqCst) == 0 {
                break;
            }
            // Register before re-checking to close the lost-wakeup window.
            let notified = slot.lease_notify.notified();
            if slot.leases.load(SeqCst) == 0 {
                break;
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
    }

    fn spawn_keyed_retirement(slot: Arc<Slot>, cell: BoundBackendCell, grace: Duration) {
        let agent = slot.entry.load().id.clone();
        tokio::spawn(async move {
            Self::wait_for_slot_drain(&slot, grace).await;
            cell.retirement_finished.store(true, SeqCst);
            std::sync::atomic::fence(SeqCst);
            if let Some(backend) = cell.backend.get() {
                if !cell.retire_claimed.swap(true, SeqCst) {
                    let _ = Self::retire_join_or_refuse(&agent, backend).await;
                }
            }
        });
    }

    /// Start `slot`'s idle watcher unless idle retirement is disabled, the slot is already retired,
    /// or this slot instance already has one. Called after every successful backend acquisition.
    fn start_idle_watch(&self, slot: &Arc<Slot>) {
        if self.idle_ttl.is_zero() || slot.idle_watch.get().is_some() || slot.retired.load(SeqCst) {
            return;
        }
        slot.idle_watch.get_or_init(|| {
            tokio::spawn(Self::watch_idle(IdleWatch {
                slot: Arc::downgrade(slot),
                leases: slot.leases.clone(),
                lease_notify: slot.lease_notify.clone(),
                lease_acquisitions: slot.lease_acquisitions.clone(),
                retired: slot.retired.clone(),
                state: Arc::downgrade(&self.state),
                write_lock: Arc::downgrade(&self.write_lock),
                ttl: self.idle_ttl,
                grace: self.grace,
                #[cfg(test)]
                seam_hook: self.idle_seam_hook.clone(),
            }))
        });
    }

    /// Detached idle watcher for one slot instance. Parks on `lease_notify` (notified by every
    /// lease drop and every retirement) and fires only once `leases` has stayed at zero for a whole
    /// `ttl`: a lease drop inside the window restarts the clock, and the acquisition epoch read
    /// when the clock started catches any round trip the wakeup misses. Ends once the slot is
    /// retired by any path or the registry is gone.
    async fn watch_idle(watch: IdleWatch) {
        loop {
            // Register before checking so a lease drop between the check and the await is kept.
            let notified = watch.lease_notify.notified();
            tokio::pin!(notified);
            if watch.retired.load(SeqCst) {
                return;
            }
            // Read the epoch BEFORE the idle check: any lease the count misses bumps it later.
            let epoch = watch.lease_acquisitions.load(SeqCst);
            if watch.leases.load(SeqCst) > 0 {
                notified.await;
                continue;
            }
            tokio::select! {
                _ = &mut notified => continue,
                _ = tokio::time::sleep(watch.ttl) => {}
            }
            // Used inside the window (still held, or dropped before its wakeup): restart.
            if watch.leases.load(SeqCst) > 0 || watch.lease_acquisitions.load(SeqCst) != epoch {
                continue;
            }
            if Self::retire_idle_slot(&watch, epoch).await {
                return;
            }
        }
    }

    /// `invalidate`'s swap for an idle slot, under the writer lock and only if this exact instance
    /// is still mapped and unretired and [`Slot::claim_idle`] proves no lease has been taken since
    /// the idle clock started at `epoch`. Returns `false` when a lease intervened and the watcher
    /// should keep watching; `true` once the slot is retired (here or by another path) or the
    /// registry is gone.
    async fn retire_idle_slot(watch: &IdleWatch, epoch: u64) -> bool {
        let (Some(slot), Some(state), Some(write_lock)) = (
            watch.slot.upgrade(),
            watch.state.upgrade(),
            watch.write_lock.upgrade(),
        ) else {
            return true;
        };
        let _g = write_lock.lock().await;
        let cur = state.load_full();
        let entry = cur
            .entries
            .get(&slot.entry.load().id)
            .cloned()
            .unwrap_or_else(|| slot.entry.load_full());
        let mapped = cur
            .slots
            .get(&entry.id)
            .is_some_and(|live| Arc::ptr_eq(live, &slot));
        if !mapped || slot.retired.load(SeqCst) {
            return true;
        }
        let mut next = cur.slots.clone();
        next.insert(entry.id.clone(), Slot::new_arc(Arc::clone(&entry)));

        watch.pause_at(IdleSeam::BeforeClaim).await;
        // A lease taken at ANY point since `epoch` (including while we waited for the lock or just
        // now) fails the claim; every lease taken after the claim sees it and backs off.
        if !slot.claim_idle(epoch) {
            return false;
        }
        watch.pause_at(IdleSeam::AfterClaim).await;
        state.store(Arc::new(State {
            generation: cur.generation,
            slots: next,
            entries: cur.entries.clone(),
            default: cur.default.clone(),
            billing_identities: Arc::clone(&cur.billing_identities),
        }));
        slot.retired.store(true, SeqCst);
        tracing::info!(
            agent = entry.id.as_str(),
            idle_secs = watch.ttl.as_secs(),
            "registry retiring idle backend"
        );
        Self::spawn_retirement(slot, watch.grace);
        true
    }
}

#[async_trait::async_trait]
impl AgentRegistry for Registry {
    async fn resolve(&self, id: &AgentId) -> Result<Resolved, BridgeError> {
        self.resolve_with_observer(id, Arc::new(NoopDiagnosticObserver::default()), None)
            .await
    }

    async fn resolve_observed(
        &self,
        id: &AgentId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<Resolved, BridgeError> {
        self.resolve_with_observer(id, observer, None).await
    }

    fn supports_admitted_resolution(&self) -> bool {
        true
    }
    async fn resolve_admitted_observed(
        &self,
        entry: &Arc<AgentEntry>,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<Resolved, BridgeError> {
        self.resolve_with_observer(&entry.id, observer, Some(entry))
            .await
    }

    fn bind_entry_use(&self, id: &AgentId) -> Option<BoundEntryUseV1> {
        loop {
            // Capture slot, entry, generation, and billing identities from ONE immutable state
            // snapshot (Issue #212). The lease is acquired before inspecting `retired`, matching
            // `resolve_with_observer` and closing the zero-lease retirement window.
            let (generation, slot, entry, billing) = {
                let state = self.state.load();
                let slot = state.slots.get(id).cloned()?;
                let entry = state.entries.get(id).cloned()?;
                let billing = bridge_core::accounting::BillingSnapshotV1::new(Arc::clone(
                    &state.billing_identities,
                ));
                (state.generation, slot, entry, billing)
            };
            let lease = LeaseGuard::acquire(&slot);
            // An idle-retirement claim is held only for a few synchronous steps under the writer
            // lock before it is either dropped or followed by the swap, so retrying is bounded.
            if slot.idle_retiring.load(SeqCst) || slot.retired.load(SeqCst) {
                drop(lease);
                continue;
            }

            // Revalidate that this exact generation and slot are still live after acquiring the
            // lease. A concurrent config-only or replacing reload bumps `generation`; a replacing
            // reload also sets `retired` synchronously after its state swap. Either mismatch
            // retries cleanly without returning a mixed-generation token.
            let still_live = {
                let state = self.state.load();
                state.generation == generation
                    && state
                        .slots
                        .get(id)
                        .is_some_and(|mapped| Arc::ptr_eq(mapped, &slot))
                    && state
                        .entries
                        .get(id)
                        .is_some_and(|mapped| Arc::ptr_eq(mapped, &entry))
            } && !slot.retired.load(SeqCst);
            if !still_live {
                drop(lease);
                continue;
            }

            let serial = self.next_bound_use.fetch_add(1, SeqCst);
            return Some(BoundEntryUseV1 {
                use_token: EntryUseTokenV1::new_with_billing(
                    slot, &entry, serial, generation, billing,
                ),
                entry,
                lease: Box::new(lease),
            });
        }
    }

    async fn resolve_bound_entry(
        &self,
        bound: &BoundEntryUseV1,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<Resolved, BridgeError> {
        let Some(slot) = bound.use_token.downcast_slot::<Slot>() else {
            return Err(BridgeError::BindUnsupported);
        };
        if !bound.use_token.matches_entry(&bound.entry) {
            return Err(BridgeError::ConfigMismatch {
                field: "bound_entry",
            });
        }
        if slot.retirement_finished.load(SeqCst) {
            return Err(BridgeError::SessionExpired);
        }

        Self::observe_resolve(&observer, PhaseStatus::Started, None).await?;
        let initialized_here = Arc::new(AtomicBool::new(false));
        let initialized_in_closure = initialized_here.clone();
        let entry_for_spawn = Arc::clone(&bound.entry);
        let observer_for_spawn = observer.clone();
        let backend = match slot
            .backend
            .get_or_try_init(|| {
                initialized_in_closure.store(true, SeqCst);
                (self.spawn)(entry_for_spawn, None, observer_for_spawn)
            })
            .await
        {
            Ok(backend) => backend.clone(),
            Err(error) => {
                Self::observe_resolve(
                    &observer,
                    PhaseStatus::Failed,
                    Some("backend.initialize_failed"),
                )
                .await?;
                return Err(error);
            }
        };

        // `bound.lease` kept this slot pinned across the spawn, so a concurrent reload's
        // retirement task normally waits for `leases == 0`. If its grace deadline already elapsed
        // and it finished before our spawn completed, retire this late backend unconditionally
        // (retire is idempotent) so neither initializer nor waiter drop can leak it.
        std::sync::atomic::fence(SeqCst);
        if slot.retirement_finished.load(SeqCst) {
            if !slot.backend_retire_claimed.swap(true, SeqCst) {
                let _ = Self::retire_join_or_refuse(&bound.entry.id, &backend).await;
            }
            Self::observe_resolve(&observer, PhaseStatus::Failed, Some("backend.slot_retired"))
                .await?;
            return Err(BridgeError::SessionExpired);
        }

        let lease = LeaseGuard::acquire(&slot);
        self.start_idle_watch(&slot);
        let code = (!initialized_here.load(SeqCst)).then_some("backend.reused");
        Self::observe_resolve(&observer, PhaseStatus::Completed, code).await?;
        // Recheck after the final observer await: if retirement grace expired while the
        // completion observer was pending, retire exactly once and refuse instead of returning
        // a drained backend.
        if slot.retirement_finished.load(SeqCst) {
            drop(lease);
            if !slot.backend_retire_claimed.swap(true, SeqCst) {
                let _ = Self::retire_join_or_refuse(&bound.entry.id, &backend).await;
            }
            return Err(BridgeError::SessionExpired);
        }
        Ok(Resolved {
            entry: Arc::clone(&bound.entry),
            backend,
            lease: Box::new(lease),
        })
    }

    fn billing_snapshot_for_lease(
        &self,
        agent: &AgentId,
        lease: &dyn Lease,
    ) -> Result<Option<bridge_core::accounting::BillingSnapshotV1>, BridgeError> {
        self.entry_and_billing_for_lease(agent, lease)
            .map(|(_, billing)| billing)
    }

    fn entry_and_billing_for_lease(
        &self,
        agent: &AgentId,
        lease: &dyn Lease,
    ) -> Result<
        (
            Option<Arc<AgentEntry>>,
            Option<bridge_core::accounting::BillingSnapshotV1>,
        ),
        BridgeError,
    > {
        let state = self.state.load();
        if lease.is_retired() {
            return Err(BridgeError::SessionExpired);
        }
        let matches_live_slot = match lease.slot_identity() {
            Some(expected) => state
                .slots
                .get(agent)
                .is_some_and(|slot| Arc::as_ptr(slot) as usize == expected),
            None => true,
        };
        if !matches_live_slot {
            return Err(BridgeError::SessionExpired);
        }
        Ok((
            state.entries.get(agent).cloned(),
            Some(bridge_core::accounting::BillingSnapshotV1::new(Arc::clone(
                &state.billing_identities,
            ))),
        ))
    }

    async fn invalidate_bound_entry(&self, bound: &BoundEntryUseV1) {
        let Some(slot) = bound.use_token.downcast_slot::<Slot>() else {
            return;
        };
        let _guard = self.write_lock.lock().await;
        let current = self.state.load_full();
        let still_live = current
            .slots
            .get(&bound.entry.id)
            .is_some_and(|mapped| Arc::ptr_eq(mapped, &slot))
            && !slot.retired.load(SeqCst);
        if !still_live {
            return;
        }
        let entry = current
            .entries
            .get(&bound.entry.id)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&bound.entry));
        let mut next = current.slots.clone();
        next.insert(bound.entry.id.clone(), Slot::new_arc(entry));
        self.state.store(Arc::new(State {
            generation: current.generation,
            slots: next,
            entries: current.entries.clone(),
            default: current.default.clone(),
            billing_identities: Arc::clone(&current.billing_identities),
        }));
        slot.retired.store(true, SeqCst);
        Self::spawn_retirement(slot, INVALIDATE_RETIRE_GRACE);
    }

    fn billing_snapshot(&self) -> Option<bridge_core::accounting::BillingSnapshotV1> {
        let state = self.state.load();
        Some(bridge_core::accounting::BillingSnapshotV1::new(Arc::clone(
            &state.billing_identities,
        )))
    }

    async fn resolve_bound(
        &self,
        bound: &BoundEntryUseV1,
        effect: &bridge_core::execution_policy::BoundProviderEffectV1,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<Arc<dyn AgentBackend>, BridgeError> {
        let Some(slot) = bound.use_token.downcast_slot::<Slot>() else {
            return Err(BridgeError::BindUnsupported);
        };
        if !bound.use_token.matches_entry(&bound.entry)
            || effect.frozen().effect.agent != bound.entry.id
            || effect.frozen().effect.mcp_delivery_digest != *effect.delivery().digest()
            || effect.frozen().effect.effective_session_cwd
                != *effect.frozen().checkout.effective_cwd()
        {
            return Err(BridgeError::ConfigMismatch {
                field: "bound_provider_effect",
            });
        }
        if slot.retirement_finished.load(SeqCst) {
            return Err(BridgeError::SessionExpired);
        }

        Self::observe_resolve(&observer, PhaseStatus::Started, None).await?;
        let initialized_here = Arc::new(AtomicBool::new(false));
        let initialized_in_closure = initialized_here.clone();
        let entry_for_spawn = bound.entry.clone();
        let observer_for_spawn = observer.clone();
        let scope = bound_backend_scope(&bound.entry, effect.delivery().payload())?;
        if matches!(scope, BoundBackendScope::EffectKeyedProcess) && !self.bound_aware_spawn {
            Self::observe_resolve(
                &observer,
                PhaseStatus::Failed,
                Some("backend.bound_spawn_unsupported"),
            )
            .await?;
            return Err(BridgeError::BindUnsupported);
        }
        let keyed_cell = if matches!(scope, BoundBackendScope::EffectKeyedProcess) {
            let key = effect.frozen().effect.effect_digest.as_str().to_owned();
            let mut map = slot
                .bound_backends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.retirement_finished.load(SeqCst) {
                drop(map);
                Self::observe_resolve(&observer, PhaseStatus::Failed, Some("backend.slot_retired"))
                    .await?;
                return Err(BridgeError::SessionExpired);
            }
            Some(map.entry(key).or_insert_with(KeyedBackendCell::new).clone())
        } else {
            None
        };
        let cell = keyed_cell
            .as_ref()
            .map_or(&slot.backend, |cell| &cell.backend);
        let bound_effect = matches!(scope, BoundBackendScope::EffectKeyedProcess)
            .then(|| Arc::new(effect.clone()));
        let backend = match cell
            .get_or_try_init(|| {
                initialized_in_closure.store(true, SeqCst);
                (self.spawn)(entry_for_spawn, bound_effect, observer_for_spawn)
            })
            .await
        {
            Ok(backend) => backend.clone(),
            Err(error) => {
                Self::observe_resolve(
                    &observer,
                    PhaseStatus::Failed,
                    Some("backend.initialize_failed"),
                )
                .await?;
                return Err(error);
            }
        };

        // `bound.lease` normally keeps this slot pinned across the spawn, so a concurrent
        // reload's retirement waits for `leases == 0`. If retirement grace already elapsed
        // (or a keyed cell was invalidated and drained), retire this late backend exactly once
        // and refuse rather than returning a backend from a drained slot.
        std::sync::atomic::fence(SeqCst);
        let cell_retired = keyed_cell
            .as_ref()
            .is_some_and(|cell| cell.retirement_finished.load(SeqCst));
        if slot.retirement_finished.load(SeqCst) || cell_retired {
            let claim = keyed_cell
                .as_ref()
                .map_or(slot.backend_retire_claimed.as_ref(), |cell| {
                    &cell.retire_claimed
                });
            if !claim.swap(true, SeqCst) {
                let _ = Self::retire_join_or_refuse(&bound.entry.id, &backend).await;
            }
            Self::observe_resolve(&observer, PhaseStatus::Failed, Some("backend.slot_retired"))
                .await?;
            return Err(BridgeError::SessionExpired);
        }

        // The lease captured by `bind_entry_use` keeps this exact slot alive. Do not reject a
        // later retirement here while draining: a reload after binding must not redirect or abort
        // the already admitted provider effect.
        self.start_idle_watch(&slot);
        let code = (!initialized_here.load(SeqCst)).then_some("backend.reused");
        Self::observe_resolve(&observer, PhaseStatus::Completed, code).await?;
        // Recheck after the final observer await so a slot or keyed cell that finished draining
        // while `observe_resolve(Completed)` was paused can never return an already-drained
        // backend.
        let cell_retired = keyed_cell
            .as_ref()
            .is_some_and(|cell| cell.retirement_finished.load(SeqCst));
        if slot.retirement_finished.load(SeqCst) || cell_retired {
            let claim = keyed_cell
                .as_ref()
                .map_or(slot.backend_retire_claimed.as_ref(), |cell| {
                    &cell.retire_claimed
                });
            if !claim.swap(true, SeqCst) {
                let _ = Self::retire_join_or_refuse(&bound.entry.id, &backend).await;
            }
            return Err(BridgeError::SessionExpired);
        }
        Ok(backend)
    }

    async fn invalidate_bound(
        &self,
        bound: &BoundEntryUseV1,
        effect_digest: &bridge_core::execution_policy::Sha256HexV1,
    ) {
        let Some(slot) = bound.use_token.downcast_slot::<Slot>() else {
            return;
        };
        if !bound.use_token.matches_entry(&bound.entry) {
            return;
        }

        let _guard = self.write_lock.lock().await;
        let current = self.state.load_full();
        let still_exact = current
            .slots
            .get(&bound.entry.id)
            .is_some_and(|mapped| Arc::ptr_eq(mapped, &slot))
            && current
                .entries
                .get(&bound.entry.id)
                .is_some_and(|mapped| Arc::ptr_eq(mapped, &bound.entry))
            && !slot.retired.load(SeqCst);
        if !still_exact {
            return;
        }

        use bridge_core::mcp::McpDelivery;
        let effect_keyed = match (bound.entry.kind, bound.entry.mcp_delivery) {
            (AgentKind::Acp, McpDelivery::CodexNative | McpDelivery::KiroNative) => true,
            (AgentKind::Acp, McpDelivery::Acp)
            | (AgentKind::Api, McpDelivery::Acp)
            | (AgentKind::Api, McpDelivery::CodexNative)
            | (AgentKind::Api, McpDelivery::KiroNative)
            | (AgentKind::ContainerRw, McpDelivery::Acp)
            | (AgentKind::ContainerRw, McpDelivery::CodexNative)
            | (AgentKind::ContainerRw, McpDelivery::KiroNative) => false,
        };
        if effect_keyed {
            let removed = slot
                .bound_backends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(effect_digest.as_str());
            if let Some(backend) = removed {
                Self::spawn_keyed_retirement(slot, backend, INVALIDATE_RETIRE_GRACE);
            }
            return;
        }

        let mut next = current.slots.clone();
        next.insert(
            bound.entry.id.clone(),
            Slot::new_arc(Arc::clone(&bound.entry)),
        );
        self.state.store(Arc::new(State {
            generation: current.generation,
            slots: next,
            entries: current.entries.clone(),
            default: current.default.clone(),
            billing_identities: Arc::clone(&current.billing_identities),
        }));
        slot.retired.store(true, SeqCst);
        Self::spawn_retirement(slot, INVALIDATE_RETIRE_GRACE);
    }

    fn default_id(&self) -> AgentId {
        self.state.load().default.clone()
    }

    fn configured_effective(&self, id: &AgentId) -> Option<bridge_core::domain::EffectiveConfig> {
        let state = self.state.load();
        let entry = state.entries.get(id)?;
        Some(bridge_core::domain::effective_config(entry.as_ref(), None))
    }

    fn mcp_advertisement(&self) -> Vec<(String, Vec<String>)> {
        // Read each entry from the immutable snapshot — NO spawn — and report the MCP server names
        // for agents that have any. Sorted for a stable agent-card (ADR-0028).
        let st = self.state.load();
        let mut out: Vec<(String, Vec<String>)> = st
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                if entry.mcp.is_empty() {
                    None
                } else {
                    Some((
                        id.as_str().to_string(),
                        entry.mcp.iter().map(|m| m.name.clone()).collect(),
                    ))
                }
            })
            .collect();
        out.sort();
        out
    }

    async fn apply(&self, desired: RegistrySnapshot) -> Result<(), BridgeError> {
        let _g = self.write_lock.lock().await;
        // Atomic reconcile [spec §7, Issue #212]:
        //  - validate first → malformed config is rejected before any state change.
        //  - reuse the live slot for a config-only edit (same spawn-frozen identity)
        //    so its warm OnceCell backend + active leases survive [req #1].
        //  - a new slot for an add OR any spawn-frozen identity change.
        //  - swap (generation, slots, entries, default, billing_identities) in ONE store →
        //    no partial-snapshot or config/billing skew window.
        //  - retire by slot-INSTANCE identity (Arc ptr) = removed ∪ replaced [req #2];
        //    retired slots are simply absent from `next` so resolve can't livelock [req #3].
        validate(&desired)?;
        let old = self.state.load_full();
        let mut next: HashMap<AgentId, Arc<Slot>> = HashMap::new();
        let mut next_entries: HashMap<AgentId, Arc<AgentEntry>> =
            HashMap::with_capacity(desired.entries.len());
        let mut reused_entry_updates: Vec<(Arc<Slot>, Arc<AgentEntry>)> = Vec::new();
        for e in desired.entries {
            // `e` is owned; clone the id before moving `e` into the Arc.
            let id = e.id.clone();
            let entry = Arc::new(e);
            let reuse = old.slots.get(&id).filter(|_| {
                old.entries.get(&id).is_some_and(|c| {
                    c.cmd == entry.cmd
                        && c.base_url == entry.base_url
                        && c.args == entry.args
                        && c.cwd == entry.cwd
                        && c.auth_method == entry.auth_method
                        && c.pre_authenticated == entry.pre_authenticated
                        && c.kind == entry.kind
                        // These are frozen into the backend at spawn and never refreshed on warm reuse,
                        // so a change to any MUST force a fresh slot. In particular, auth policy changes
                        // must not leave an already-spawned connection alive under the old policy.
                        && c.sandbox == entry.sandbox
                        && c.session_cwd == entry.session_cwd
                        && c.api_key_env == entry.api_key_env
                        && c.watchdog == entry.watchdog
                        && c.liveness == entry.liveness
                        && c.mcp == entry.mcp
                        && c.mcp_delivery == entry.mcp_delivery
                        && c.rename_new_sessions == entry.rename_new_sessions
                })
            });
            match reuse {
                // Config-only edit: keep the warm slot; publish the new entry atomically via `State`.
                Some(cur) => {
                    reused_entry_updates.push((cur.clone(), Arc::clone(&entry)));
                    next.insert(id.clone(), cur.clone());
                }
                // Add OR cmd/args/cwd/auth change → fresh slot (cold backend).
                None => {
                    next.insert(id.clone(), Slot::new_arc(Arc::clone(&entry)));
                }
            }
            next_entries.insert(id, entry);
        }

        // ATOMIC: store generation, slots, entries, default, and billing together in ONE ArcSwap swap.
        self.state.store(Arc::new(State {
            generation: old.generation + 1,
            slots: next.clone(),
            entries: next_entries,
            default: desired.default,
            billing_identities: Arc::from(desired.billing_identities),
        }));
        for (slot, entry) in reused_entry_updates {
            slot.entry.store(entry);
        }

        // Retire by slot-instance identity = removed ∪ replaced. The old `State` Arc
        // (and thus the removed slots + their leases) stays alive until this loop ends.
        for (id, s) in old.slots.iter() {
            let kept = next.get(id).is_some_and(|n| Arc::ptr_eq(n, s));
            if !kept {
                // Mark retired SYNCHRONOUSLY (closes resolve's spawn/retire race:
                // resolve takes a lease, then re-checks this flag and bails). Then hand
                // the slot to a detached lease-draining task that awaits leases==0 (or
                // the grace deadline) before retire(). apply() never .awaits the retire,
                // so a config reload can't block on a slow in-flight lease. [spec §7]
                s.retired.store(true, SeqCst);
                Self::spawn_retirement(s.clone(), self.grace);
            }
        }
        Ok(())
    }

    async fn invalidate(&self, agent: &AgentId) {
        let _g = self.write_lock.lock().await;
        let cur = self.state.load_full();
        let Some(old_slot) = cur.slots.get(agent).cloned() else {
            return;
        };
        let entry = cur
            .entries
            .get(agent)
            .cloned()
            .unwrap_or_else(|| old_slot.entry.load_full());
        let mut next = cur.slots.clone();
        next.insert(agent.clone(), Slot::new_arc(entry));
        self.state.store(Arc::new(State {
            generation: cur.generation,
            slots: next,
            entries: cur.entries.clone(),
            default: cur.default.clone(),
            billing_identities: Arc::clone(&cur.billing_identities),
        }));

        old_slot.retired.store(true, SeqCst);
        Self::spawn_retirement(old_slot, INVALIDATE_RETIRE_GRACE);
    }

    fn entry_snapshot(&self, id: &AgentId) -> Option<Arc<AgentEntry>> {
        let st = self.state.load();
        st.entries.get(id).cloned()
    }

    fn list(&self) -> Vec<AgentId> {
        self.state.load().slots.keys().cloned().collect()
    }
}

#[cfg(test)]
impl Registry {
    /// Test-only: current active-lease count for a slot (0 if absent).
    fn lease_count(&self, id: &AgentId) -> usize {
        self.state
            .load()
            .slots
            .get(id)
            .map(|s| s.leases.load(SeqCst))
            .unwrap_or(0)
    }

    /// Test-only: the `Arc<Slot>` instance currently mapped for `id` (clone of the
    /// Arc, so identity is preserved for `Arc::ptr_eq` checks). `None` if absent.
    fn slot_arc(&self, id: &AgentId) -> Option<Arc<Slot>> {
        self.state.load().slots.get(id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_core::diagnostics::{DiagnosticPhase, InMemoryDiagnosticObserver, PhaseStatus};
    use bridge_core::domain::{AgentKind, Effort, RegistrySnapshot, WatchdogConfig};
    use bridge_core::ids::SessionId;
    use bridge_core::mcp::{McpDelivery, McpServerSpec};
    use bridge_core::ports::{BackendResourceFlightV1, BackendStream, DiagnosticObserver, Update};
    use std::collections::BTreeMap;
    use std::sync::Mutex as StdMutex;

    // A backend that records its `retire()` calls into a shared counter, so
    // reconcile tests can assert that removed/replaced backends were retired.
    struct FakeBackend {
        retired: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl AgentBackend for FakeBackend {
        async fn prompt(
            &self,
            _s: &SessionId,
            _p: Vec<bridge_core::domain::Part>,
        ) -> Result<BackendStream, BridgeError> {
            Ok(Box::pin(futures::stream::once(async {
                Ok(Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                })
            })))
        }
        async fn cancel(&self, _s: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }
        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            Ok(BackendResourceFlightV1::LegacyV2)
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            self.retired.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    struct RefusingBackend {
        exposures: Arc<AtomicUsize>,
        retired: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentBackend for RefusingBackend {
        async fn prompt(
            &self,
            _session: &SessionId,
            _parts: Vec<bridge_core::domain::Part>,
        ) -> Result<BackendStream, BridgeError> {
            Ok(Box::pin(futures::stream::empty()))
        }

        async fn cancel(&self, _session: &SessionId) -> Result<(), BridgeError> {
            Ok(())
        }

        fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
            self.exposures.fetch_add(1, SeqCst);
            Err(BridgeError::ResourceFlightUnsupported)
        }

        async fn retire(&self) -> Result<(), BridgeError> {
            self.retired.fetch_add(1, SeqCst);
            Ok(())
        }
    }

    fn entry(id: &str) -> AgentEntry {
        AgentEntry {
            id: AgentId::parse(id).unwrap(),
            cmd: Some("fake-cmd".into()),
            base_url: None,
            api_key_env: None,
            args: vec![],
            kind: AgentKind::Acp,
            model_provider: None,
            model: None,
            effort: None::<Effort>,
            mode: None,
            preflight: false,
            fallback_models: vec![],
            cwd: None,
            session_cwd: None,
            sandbox: None,
            watchdog: None,
            liveness: None,
            auth_method: None,
            pre_authenticated: false,
            host_fallback_eligible: false,
            rename_new_sessions: false,
            name: None,
            description: None,
            tags: vec![],
            version: None,
            mcp: vec![],
            mcp_delivery: Default::default(),
            extensions: BTreeMap::new(),
        }
    }

    /// Poll a retire-counter until it reaches `want`, bounded so a regression
    /// fails fast instead of hanging. The detached retirement task is driven by a
    /// `Notify` wakeup, so this resolves promptly once the lease is dropped.
    async fn await_retired(retired: &Arc<AtomicUsize>, want: usize) {
        let fut = async {
            while retired.load(SeqCst) < want {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(1), fut)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out waiting for retire count {} (got {})",
                    want,
                    retired.load(SeqCst)
                )
            });
    }

    async fn await_counter(label: &str, counter: &Arc<AtomicUsize>, want: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while counter.load(SeqCst) < want {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for {label} count {want} (got {})",
                counter.load(SeqCst)
            )
        });
    }

    fn refusing_backend() -> (Arc<dyn AgentBackend>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let exposures = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let backend: Arc<dyn AgentBackend> = Arc::new(RefusingBackend {
            exposures: exposures.clone(),
            retired: retired.clone(),
        });
        (backend, exposures, retired)
    }

    fn fixed_spawn(backend: Arc<dyn AgentBackend>) -> SpawnFn {
        Arc::new(move |_entry| {
            let backend = backend.clone();
            Box::pin(async move { Ok(backend) })
        })
    }

    fn snapshot(ids: &[&str]) -> RegistrySnapshot {
        RegistrySnapshot {
            billing_identities: vec![],
            default: AgentId::parse(ids[0]).unwrap(),
            entries: ids.iter().map(|i| entry(i)).collect(),
            allowed_cmds: vec!["fake-cmd".into()],
        }
    }

    /// A single-entry `kind="api"` snapshot (no cmd, has base_url) — Task 15.
    fn api_snap() -> RegistrySnapshot {
        RegistrySnapshot {
            billing_identities: vec![],
            default: AgentId::parse("ollama").unwrap(),
            entries: vec![AgentEntry {
                id: AgentId::parse("ollama").unwrap(),
                cmd: None,
                args: vec![],
                kind: AgentKind::Api,
                base_url: Some("http://h/v1".into()),
                api_key_env: None,
                model_provider: None,
                model: None,
                effort: None,
                mode: None,
                preflight: false,
                fallback_models: vec![],
                cwd: None,
                session_cwd: None,
                sandbox: None,
                watchdog: None,
                liveness: None,
                auth_method: None,
                pre_authenticated: false,
                host_fallback_eligible: false,
                rename_new_sessions: false,
                name: None,
                description: None,
                tags: vec![],
                version: None,
                mcp: vec![],
                mcp_delivery: Default::default(),
                extensions: Default::default(),
            }],
            allowed_cmds: vec![],
        }
    }

    #[test]
    fn validate_allows_api_entry_without_cmd() {
        assert!(validate(&api_snap()).is_ok());
    }

    #[test]
    fn validate_rejects_api_entry_missing_base_url() {
        let mut s = api_snap();
        s.entries[0].base_url = None;
        assert!(validate(&s).is_err());
    }

    #[tokio::test]
    async fn bound_use_resolves_the_exact_entry_arc_after_config_only_reload() {
        use bridge_core::diagnostics::NoopDiagnosticObserver;
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };

        let spawned_models = Arc::new(StdMutex::new(Vec::new()));
        let captured = spawned_models.clone();
        let spawn: SpawnFn = Arc::new(move |entry| {
            let captured = captured.clone();
            Box::pin(async move {
                captured.lock().unwrap().push(entry.model.clone());
                Ok(Arc::new(FakeBackend {
                    retired: Arc::new(AtomicUsize::new(0)),
                }) as Arc<dyn AgentBackend>)
            })
        });
        let mut initial = snapshot(&["a"]);
        initial.entries[0].model = Some("model-a".into());
        let registry = Registry::new(initial, spawn).unwrap();
        let id = AgentId::parse("a").unwrap();
        let bound = registry
            .bind_entry_use(&id)
            .expect("bound registry support");

        let bundle = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
            entry: &bound.entry,
            overrides: None,
            node: PolicyNodeRefV1::from_node_id(0, "node"),
            logical_session: FrozenProviderLogicalSessionV1::Execute {
                candidate_ordinal: 0,
            },
            checkout: freeze_direct_checkout_v1(bridge_core::SessionCwd::parse("/repo").unwrap()),
            provider_effect_key: None,
        })
        .unwrap();

        let mut reloaded = snapshot(&["a"]);
        reloaded.entries[0].model = Some("model-b".into());
        registry.apply(reloaded).await.unwrap();
        assert!(matches!(
            registry
                .resolve_admitted_observed(
                    &bound.entry,
                    Arc::new(NoopDiagnosticObserver::default())
                )
                .await,
            Err(BridgeError::ConfigMismatch {
                field: "fallback entry"
            })
        ));
        assert!(spawned_models.lock().unwrap().is_empty());
        registry
            .resolve_bound(
                &bound,
                &bundle.bound,
                Arc::new(NoopDiagnosticObserver::default()),
            )
            .await
            .unwrap();
        assert_eq!(bound.entry.model.as_deref(), Some("model-a"));
        assert_eq!(
            spawned_models.lock().unwrap().as_slice(),
            &[Some("model-a".into())]
        );
    }

    #[tokio::test]
    async fn bound_use_survives_replacing_reload_without_redirecting_to_new_slot() {
        use bridge_core::diagnostics::NoopDiagnosticObserver;
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };

        let spawned_args = Arc::new(StdMutex::new(Vec::new()));
        let captured = spawned_args.clone();
        let spawn: SpawnFn = Arc::new(move |entry| {
            let captured = captured.clone();
            Box::pin(async move {
                captured.lock().unwrap().push(entry.args.clone());
                Ok(Arc::new(FakeBackend {
                    retired: Arc::new(AtomicUsize::new(0)),
                }) as Arc<dyn AgentBackend>)
            })
        });
        let mut initial = snapshot(&["a"]);
        initial.entries[0].args = vec!["old".into()];
        let registry = Registry::new(initial, spawn).unwrap();
        let id = AgentId::parse("a").unwrap();
        let bound = registry
            .bind_entry_use(&id)
            .expect("bound registry support");
        let bundle = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
            entry: &bound.entry,
            overrides: None,
            node: PolicyNodeRefV1::from_node_id(0, "node"),
            logical_session: FrozenProviderLogicalSessionV1::Execute {
                candidate_ordinal: 0,
            },
            checkout: freeze_direct_checkout_v1(bridge_core::SessionCwd::parse("/repo").unwrap()),
            provider_effect_key: None,
        })
        .unwrap();

        let mut replacement = snapshot(&["a"]);
        replacement.entries[0].args = vec!["new".into()];
        registry.apply(replacement).await.unwrap();
        assert!(matches!(
            registry
                .resolve_admitted_observed(
                    &bound.entry,
                    Arc::new(NoopDiagnosticObserver::default())
                )
                .await,
            Err(BridgeError::ConfigMismatch {
                field: "fallback entry"
            })
        ));
        assert!(spawned_args.lock().unwrap().is_empty());
        registry
            .resolve_bound(
                &bound,
                &bundle.bound,
                Arc::new(NoopDiagnosticObserver::default()),
            )
            .await
            .unwrap();

        assert!(bound.lease.is_retired());
        assert_eq!(spawned_args.lock().unwrap().as_slice(), &[vec!["old"]]);
    }

    #[tokio::test]
    async fn bound_use_rejects_an_effect_for_a_different_agent() {
        use bridge_core::diagnostics::NoopDiagnosticObserver;
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };

        let spawn: SpawnFn = Arc::new(|_entry| {
            Box::pin(async move {
                Ok(Arc::new(FakeBackend {
                    retired: Arc::new(AtomicUsize::new(0)),
                }) as Arc<dyn AgentBackend>)
            })
        });
        let registry = Registry::new(snapshot(&["a", "b"]), spawn).unwrap();
        let bound_a = registry
            .bind_entry_use(&AgentId::parse("a").unwrap())
            .expect("bound registry support");
        let entry_b = registry
            .entry_snapshot(&AgentId::parse("b").unwrap())
            .unwrap();
        let bundle_b = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
            entry: &entry_b,
            overrides: None,
            node: PolicyNodeRefV1::from_node_id(0, "node"),
            logical_session: FrozenProviderLogicalSessionV1::Execute {
                candidate_ordinal: 0,
            },
            checkout: freeze_direct_checkout_v1(bridge_core::SessionCwd::parse("/repo").unwrap()),
            provider_effect_key: None,
        })
        .unwrap();

        let result = registry
            .resolve_bound(
                &bound_a,
                &bundle_b.bound,
                Arc::new(NoopDiagnosticObserver::default()),
            )
            .await;
        assert!(matches!(
            result,
            Err(BridgeError::ConfigMismatch {
                field: "bound_provider_effect"
            })
        ));
    }

    #[tokio::test]
    async fn bound_native_delivery_uses_effect_keyed_backend_subslots() {
        use bridge_core::diagnostics::NoopDiagnosticObserver;
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };

        let spawned = Arc::new(StdMutex::new(Vec::new()));
        let captured = spawned.clone();
        let spawn: BoundObservedSpawnFn = Arc::new(move |_entry, effect, _observer| {
            let captured = captured.clone();
            Box::pin(async move {
                let effect = effect.expect("native V2 spawn receives its bound effect");
                let args = match effect.delivery().payload() {
                    bridge_core::execution_policy::BoundMcpDeliveryPayloadV1::CodexNative(args) => {
                        args.clone()
                    }
                    other => panic!("expected Codex-native delivery, got {other:?}"),
                };
                captured.lock().unwrap().push((
                    effect.frozen().effect.effect_digest.clone(),
                    effect.frozen().effect.effective_session_cwd.clone(),
                    args,
                ));
                Ok(Arc::new(FakeBackend {
                    retired: Arc::new(AtomicUsize::new(0)),
                }) as Arc<dyn AgentBackend>)
            })
        });
        let mut initial = snapshot(&["a"]);
        initial.entries[0].mcp_delivery = McpDelivery::CodexNative;
        initial.entries[0].mcp = vec![McpServerSpec {
            name: "repo-nav".into(),
            command: "repo-nav-mcp".into(),
            args: vec!["--cwd".into(), "{cwd}".into()],
            env: vec![],
        }];
        let registry = Registry::new_bound_observed(initial, spawn).unwrap();
        let id = AgentId::parse("a").unwrap();

        let freeze = |bound: &BoundEntryUseV1, cwd: &str| {
            freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
                entry: &bound.entry,
                overrides: None,
                node: PolicyNodeRefV1::from_node_id(0, "node"),
                logical_session: FrozenProviderLogicalSessionV1::Execute {
                    candidate_ordinal: 0,
                },
                checkout: freeze_direct_checkout_v1(bridge_core::SessionCwd::parse(cwd).unwrap()),
                provider_effect_key: None,
            })
            .unwrap()
        };

        let bound_a = registry.bind_entry_use(&id).unwrap();
        let effect_a = freeze(&bound_a, "/repo-a");
        registry
            .resolve_bound(
                &bound_a,
                &effect_a.bound,
                Arc::new(NoopDiagnosticObserver::default()),
            )
            .await
            .unwrap();

        let bound_b = registry.bind_entry_use(&id).unwrap();
        let effect_b = freeze(&bound_b, "/repo-b");
        registry
            .resolve_bound(
                &bound_b,
                &effect_b.bound,
                Arc::new(NoopDiagnosticObserver::default()),
            )
            .await
            .unwrap();

        let bound_a_again = registry.bind_entry_use(&id).unwrap();
        let effect_a_again = freeze(&bound_a_again, "/repo-a");
        registry
            .resolve_bound(
                &bound_a_again,
                &effect_a_again.bound,
                Arc::new(NoopDiagnosticObserver::default()),
            )
            .await
            .unwrap();

        let spawned = spawned.lock().unwrap();
        assert_eq!(spawned.len(), 2);
        assert_eq!(spawned[0].1.as_str(), "/repo-a");
        assert_eq!(spawned[1].1.as_str(), "/repo-b");
        assert_ne!(spawned[0].0, spawned[1].0);
        assert!(spawned[0].2.iter().any(|arg| arg.contains("/repo-a")));
        assert!(spawned[1].2.iter().any(|arg| arg.contains("/repo-b")));
    }

    #[tokio::test]
    async fn bound_native_delivery_refuses_a_legacy_spawn_factory() {
        use bridge_core::diagnostics::NoopDiagnosticObserver;
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };

        let mut initial = snapshot(&["a"]);
        initial.entries[0].mcp_delivery = McpDelivery::CodexNative;
        let registry =
            Registry::new(initial, counting_spawn(Arc::new(AtomicUsize::new(0)), 0)).unwrap();
        let bound = registry
            .bind_entry_use(&AgentId::parse("a").unwrap())
            .unwrap();
        let bundle = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
            entry: &bound.entry,
            overrides: None,
            node: PolicyNodeRefV1::from_node_id(0, "node"),
            logical_session: FrozenProviderLogicalSessionV1::Execute {
                candidate_ordinal: 0,
            },
            checkout: freeze_direct_checkout_v1(bridge_core::SessionCwd::parse("/repo").unwrap()),
            provider_effect_key: None,
        })
        .unwrap();

        assert!(matches!(
            registry
                .resolve_bound(
                    &bound,
                    &bundle.bound,
                    Arc::new(NoopDiagnosticObserver::default()),
                )
                .await,
            Err(BridgeError::BindUnsupported)
        ));
    }

    #[tokio::test]
    async fn invalidate_bound_evicts_only_the_named_native_effect() {
        use bridge_core::diagnostics::NoopDiagnosticObserver;
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };

        let spawned = Arc::new(StdMutex::new(Vec::new()));
        let retired = Arc::new(AtomicUsize::new(0));
        let spawn: BoundObservedSpawnFn = {
            let spawned = spawned.clone();
            let retired = retired.clone();
            Arc::new(move |_entry, effect, _observer| {
                let spawned = spawned.clone();
                let retired = retired.clone();
                Box::pin(async move {
                    spawned.lock().unwrap().push(
                        effect
                            .expect("native effect")
                            .frozen()
                            .effect
                            .effect_digest
                            .clone(),
                    );
                    Ok(Arc::new(FakeBackend { retired }) as Arc<dyn AgentBackend>)
                })
            })
        };
        let mut initial = snapshot(&["a"]);
        initial.entries[0].mcp_delivery = McpDelivery::CodexNative;
        let registry = Registry::new_bound_observed(initial, spawn).unwrap();
        let id = AgentId::parse("a").unwrap();
        let freeze = |bound: &BoundEntryUseV1, cwd: &str| {
            freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
                entry: &bound.entry,
                overrides: None,
                node: PolicyNodeRefV1::from_node_id(0, "node"),
                logical_session: FrozenProviderLogicalSessionV1::Execute {
                    candidate_ordinal: 0,
                },
                checkout: freeze_direct_checkout_v1(bridge_core::SessionCwd::parse(cwd).unwrap()),
                provider_effect_key: None,
            })
            .unwrap()
        };

        let bound_a = registry.bind_entry_use(&id).unwrap();
        let effect_a = freeze(&bound_a, "/repo-a");
        let bound_b = registry.bind_entry_use(&id).unwrap();
        let effect_b = freeze(&bound_b, "/repo-b");
        for (bound, effect) in [(&bound_a, &effect_a), (&bound_b, &effect_b)] {
            registry
                .resolve_bound(
                    bound,
                    &effect.bound,
                    Arc::new(NoopDiagnosticObserver::default()),
                )
                .await
                .unwrap();
        }

        registry
            .invalidate_bound(&bound_a, &effect_a.frozen.effect.effect_digest)
            .await;
        drop(bound_a);
        let bound_a2 = registry.bind_entry_use(&id).unwrap();
        let effect_a2 = freeze(&bound_a2, "/repo-a");
        registry
            .resolve_bound(
                &bound_a2,
                &effect_a2.bound,
                Arc::new(NoopDiagnosticObserver::default()),
            )
            .await
            .unwrap();
        registry
            .resolve_bound(
                &bound_b,
                &effect_b.bound,
                Arc::new(NoopDiagnosticObserver::default()),
            )
            .await
            .unwrap();

        let spawned = spawned.lock().unwrap().clone();
        assert_eq!(spawned.len(), 3, "A, B, then replacement A only");
        assert_eq!(spawned[0], spawned[2]);
        assert_ne!(spawned[0], spawned[1]);
        drop(bound_a2);
        drop(bound_b);
        await_retired(&retired, 1).await;
        assert_eq!(retired.load(SeqCst), 1, "B remains live");
    }

    // --- B1 sandbox validate invariants (S1/S3/S4/S5/S6) ----------------------

    fn sandboxed_entry(
        id: &str,
        access: bridge_core::domain::MountAccess,
        volumes: Vec<String>,
    ) -> AgentEntry {
        use bridge_core::domain::{EgressPolicy, SandboxConfig};
        let mut e = entry(id);
        e.cmd = Some("claude-agent-acp".into()); // the inner agent cli (NOT allowlist-checked)
        e.sandbox = Some(SandboxConfig {
            runtime: Some("docker".into()),
            image: "img".into(),
            mount: "/work".into(),
            access,
            egress: EgressPolicy::Open,
            volumes,
        });
        e
    }

    fn err_reason(snap: &RegistrySnapshot) -> String {
        match validate(snap) {
            Err(BridgeError::ConfigInvalid { reason }) => reason,
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }

    #[test]
    fn s3_allowlists_runtime_not_inner_cmd() {
        use bridge_core::domain::MountAccess;
        // allowed_cmds has the RUNTIME "docker", NOT the inner cli "claude-agent-acp" → passes.
        let mut snap = snapshot(&["a"]);
        snap.entries = vec![sandboxed_entry("a", MountAccess::Ro, vec![])];
        snap.allowed_cmds = vec!["docker".into()];
        assert!(validate(&snap).is_ok());
        // runtime not allowlisted → reject (specific reason).
        snap.allowed_cmds = vec!["podman".into()];
        assert!(err_reason(&snap).contains("runtime not allowed"));
    }

    #[test]
    fn s4_rejects_rw_in_b1() {
        use bridge_core::domain::MountAccess;
        let mut snap = snapshot(&["a"]);
        snap.entries = vec![sandboxed_entry("a", MountAccess::Rw, vec![])];
        snap.allowed_cmds = vec!["docker".into()];
        assert!(err_reason(&snap).contains("container_rw")); // red-first: the SPECIFIC S4 reason
    }

    // --- B2a: ContainerRw validate arm (S4 inverted; S3/S5/S6 shared) ----------

    fn container_rw_entry(id: &str) -> AgentEntry {
        use bridge_core::domain::{AgentKind, MountAccess};
        let mut e = sandboxed_entry(id, MountAccess::Rw, vec![]);
        e.kind = AgentKind::ContainerRw;
        e
    }

    #[test]
    fn container_rw_permits_rw_with_sandbox_and_cmd() {
        let mut snap = snapshot(&["a"]);
        snap.entries = vec![container_rw_entry("a")];
        snap.allowed_cmds = vec!["docker".into()];
        assert!(
            validate(&snap).is_ok(),
            "container_rw + sandbox + cmd + access=rw must validate"
        );
    }

    #[test]
    fn container_rw_requires_sandbox() {
        let mut snap = snapshot(&["a"]);
        let mut e = container_rw_entry("a");
        e.sandbox = None;
        snap.entries = vec![e];
        snap.allowed_cmds = vec!["docker".into()];
        assert!(err_reason(&snap).contains("container_rw agent a requires sandbox"));
    }

    #[test]
    fn container_rw_requires_cmd() {
        let mut snap = snapshot(&["a"]);
        let mut e = container_rw_entry("a");
        e.cmd = None;
        snap.entries = vec![e];
        snap.allowed_cmds = vec!["docker".into()];
        assert!(err_reason(&snap).contains("container_rw agent a requires cmd"));
    }

    #[test]
    fn container_rw_forbids_base_url() {
        let mut snap = snapshot(&["a"]);
        let mut e = container_rw_entry("a");
        e.base_url = Some("http://x".into());
        snap.entries = vec![e];
        snap.allowed_cmds = vec!["docker".into()];
        assert!(err_reason(&snap).contains("container_rw agent a forbids base_url"));
    }

    #[test]
    fn container_rw_still_applies_s3_runtime_allowlist() {
        let mut snap = snapshot(&["a"]);
        snap.entries = vec![container_rw_entry("a")];
        snap.allowed_cmds = vec!["podman".into()]; // runtime is docker → not allowed
        assert!(err_reason(&snap).contains("runtime not allowed"));
    }

    #[test]
    fn s5_rejects_non_absolute_mount() {
        use bridge_core::domain::MountAccess;
        let mut snap = snapshot(&["a"]);
        let mut e = sandboxed_entry("a", MountAccess::Ro, vec![]);
        e.sandbox.as_mut().unwrap().mount = "work/rel".into();
        snap.entries = vec![e];
        snap.allowed_cmds = vec!["docker".into()];
        assert!(err_reason(&snap).contains("absolute path"));
    }

    #[test]
    fn s6_rejects_volume_nested_under_or_eq_mount() {
        use bridge_core::domain::MountAccess;
        let mut snap = snapshot(&["a"]);
        snap.allowed_cmds = vec!["docker".into()];
        // nested under the :ro mount /work → re-exposes the repo rw → REJECT.
        snap.entries = vec![sandboxed_entry(
            "a",
            MountAccess::Ro,
            vec!["/h:/work/secret".into()],
        )];
        assert!(err_reason(&snap).contains("nested under"));
        // equal to the mount → also REJECT.
        snap.entries = vec![sandboxed_entry(
            "a",
            MountAccess::Ro,
            vec!["/h:/work".into()],
        )];
        assert!(err_reason(&snap).contains("nested under"));
        // a creds vol OUTSIDE the tree passes.
        snap.entries = vec![sandboxed_entry(
            "a",
            MountAccess::Ro,
            vec!["/h:/root/.codex/auth.json".into()],
        )];
        assert!(validate(&snap).is_ok());
    }

    #[test]
    fn s1_api_must_not_set_sandbox() {
        use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};
        let mut snap = api_snap();
        snap.entries[0].sandbox = Some(SandboxConfig {
            runtime: None,
            image: "i".into(),
            mount: "/work".into(),
            access: MountAccess::Ro,
            egress: EgressPolicy::Open,
            volumes: vec![],
        });
        assert!(err_reason(&snap).contains("must not set sandbox"));
    }

    #[tokio::test]
    async fn sandbox_session_cwd_api_key_each_force_new_slot() {
        use bridge_core::domain::MountAccess;
        // Each of the three newly-keyed fields must force a NEW slot (was silently reused before).
        for mutate in [0u8, 1, 2] {
            let count = Arc::new(AtomicUsize::new(0));
            let retired = Arc::new(AtomicUsize::new(0));
            let reg = Registry::new(
                snapshot(&["a"]),
                counting_spawn_recording(count.clone(), 0, retired.clone()),
            )
            .unwrap();
            let a = AgentId::parse("a").unwrap();
            let _r = reg.resolve(&a).await.unwrap();
            let before = reg.slot_arc(&a).unwrap();

            let mut snap = snapshot(&["a"]);
            match mutate {
                0 => {
                    snap.entries[0].sandbox = sandboxed_entry("a", MountAccess::Ro, vec![]).sandbox;
                    snap.allowed_cmds = vec!["fake-cmd".into(), "docker".into()];
                }
                1 => snap.entries[0].session_cwd = Some("/work/x".into()),
                _ => snap.entries[0].api_key_env = Some("SOME_KEY".into()),
            }
            reg.apply(snap).await.unwrap();
            let after = reg.slot_arc(&a).unwrap();
            assert!(
                !Arc::ptr_eq(&before, &after),
                "mutate={mutate}: changing this field must force a NEW slot"
            );
        }
    }

    /// A SpawnFn that counts invocations and (optionally) fails the first N calls.
    /// Every spawned backend shares `retired`, so reconcile tests can assert how
    /// many backends got `retire()`d.
    fn counting_spawn_recording(
        count: Arc<AtomicUsize>,
        fail_first: usize,
        retired: Arc<AtomicUsize>,
    ) -> SpawnFn {
        let fails_left = Arc::new(AtomicUsize::new(fail_first));
        Arc::new(move |_entry| {
            let count = count.clone();
            let fails_left = fails_left.clone();
            let retired = retired.clone();
            Box::pin(async move {
                count.fetch_add(1, SeqCst);
                // Decrement-and-test: fail while there are failures budgeted.
                if fails_left.load(SeqCst) > 0 {
                    fails_left.fetch_sub(1, SeqCst);
                    return Err(BridgeError::ConfigInvalid {
                        reason: "spawn boom".into(),
                    });
                }
                Ok(Arc::new(FakeBackend { retired }) as Arc<dyn AgentBackend>)
            })
        })
    }

    /// Convenience for the existing tests that don't care about retire counts.
    fn counting_spawn(count: Arc<AtomicUsize>, fail_first: usize) -> SpawnFn {
        counting_spawn_recording(count, fail_first, Arc::new(AtomicUsize::new(0)))
    }

    #[tokio::test]
    async fn resolve_spawns_once_and_reuses() {
        let count = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(snapshot(&["a"]), counting_spawn(count.clone(), 0)).unwrap();
        let a = AgentId::parse("a").unwrap();

        let r1 = reg.resolve(&a).await;
        let r2 = reg.resolve(&a).await;
        assert!(r1.is_ok());
        assert!(r2.is_ok());
        assert_eq!(
            count.load(SeqCst),
            1,
            "backend spawned exactly once (OnceCell reuse)"
        );
    }

    #[tokio::test]
    async fn invalidate_replaces_slot_so_next_resolve_respawns() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            snapshot(&["a"]),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        let b1 = reg.resolve(&a).await.unwrap();
        assert_eq!(count.load(SeqCst), 1);
        let b2 = reg.resolve(&a).await.unwrap();
        assert_eq!(count.load(SeqCst), 1, "cached resolve must not spawn");

        reg.invalidate(&a).await;
        let b3 = reg.resolve(&a).await.unwrap();
        assert_eq!(count.load(SeqCst), 2, "invalidate forces a respawn");

        reg.invalidate(&AgentId::parse("ghost").unwrap()).await;
        assert_eq!(count.load(SeqCst), 2, "unknown invalidate is a no-op");

        drop((b1, b2));
        await_retired(&retired, 1).await;
        drop(b3);
    }

    #[tokio::test]
    async fn invalidate_waits_for_held_lease_before_retiring() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::with_grace(
            snapshot(&["a"]),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
            std::time::Duration::from_millis(20),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        let held = reg.resolve(&a).await.unwrap();
        assert_eq!(count.load(SeqCst), 1);

        reg.invalidate(&a).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            retired.load(SeqCst),
            0,
            "retry invalidation must not retire a backend while a sibling holds its lease"
        );

        drop(held);
        await_retired(&retired, 1).await;
    }

    #[tokio::test]
    async fn resolve_unknown_id_errors() {
        let reg = Registry::new(
            snapshot(&["a"]),
            counting_spawn(Arc::new(AtomicUsize::new(0)), 0),
        )
        .unwrap();
        // Resolved isn't Debug, so match on Result rather than unwrap_err().
        match reg.resolve(&AgentId::parse("nope").unwrap()).await {
            Err(BridgeError::UnknownAgent { id }) => assert_eq!(id, "nope"),
            other => panic!("expected UnknownAgent, got Ok/other: {:?}", other.err()),
        }
    }

    #[tokio::test]
    async fn lease_tracks_active() {
        let reg = Registry::new(
            snapshot(&["a"]),
            counting_spawn(Arc::new(AtomicUsize::new(0)), 0),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        let resolved = reg.resolve(&a).await.unwrap();
        assert_eq!(reg.lease_count(&a), 1, "lease incremented while held");
        drop(resolved);
        assert_eq!(reg.lease_count(&a), 0, "lease decremented on drop");
    }

    #[tokio::test]
    async fn lease_reports_retired_after_slot_removed() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            snapshot(&["a", "b"]),
            counting_spawn_recording(count, 0, retired.clone()),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        let resolved = reg.resolve(&a).await.unwrap();
        assert!(
            !resolved.lease.is_retired(),
            "lease should start live before removal"
        );

        reg.apply(snapshot(&["b"])).await.unwrap();

        assert!(
            resolved.lease.is_retired(),
            "lease should report retired after slot removal"
        );
        drop(resolved);
        await_retired(&retired, 1).await;
    }

    #[tokio::test]
    async fn spawn_failure_leaves_cell_uninitialized() {
        let count = Arc::new(AtomicUsize::new(0));
        // Fail the first spawn call, succeed thereafter.
        let reg = Registry::new(snapshot(&["a"]), counting_spawn(count.clone(), 1)).unwrap();
        let a = AgentId::parse("a").unwrap();

        let first = reg.resolve(&a).await;
        assert!(first.is_err(), "first resolve fails (spawn errored)");

        let second = reg.resolve(&a).await;
        assert!(
            second.is_ok(),
            "second resolve succeeds (cell not poisoned)"
        );
        assert_eq!(count.load(SeqCst), 2, "spawn retried after failure");
    }

    #[tokio::test]
    async fn new_rejects_invalid_default() {
        let mut snap = snapshot(&["a"]);
        snap.default = AgentId::parse("ghost").unwrap();
        // Registry isn't Debug, so match on the Result rather than unwrap_err().
        match Registry::new(snap, counting_spawn(Arc::new(AtomicUsize::new(0)), 0)) {
            Err(BridgeError::ConfigInvalid { .. }) => {}
            Err(other) => panic!("expected ConfigInvalid, got {other:?}"),
            Ok(_) => panic!("expected ConfigInvalid, got Ok"),
        }
    }

    // --- Task 4: atomic apply() reconcile -------------------------------------

    #[tokio::test]
    async fn config_only_edit_keeps_same_backend() {
        // Req #1: same cmd/args/cwd/auth_method, different model → reuse the live
        // slot (warm OnceCell backend + leases survive); only the entry config changes.
        let count = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(snapshot(&["a"]), counting_spawn(count.clone(), 0)).unwrap();
        let a = AgentId::parse("a").unwrap();

        let _r = reg.resolve(&a).await.unwrap(); // spawns + warms the backend
        assert_eq!(count.load(SeqCst), 1);
        let slot_before = reg.slot_arc(&a).unwrap();

        // config-only edit: same cmd, new model.
        let mut snap = snapshot(&["a"]);
        snap.entries[0].model = Some("opus".into());
        reg.apply(snap).await.unwrap();

        let slot_after = reg.slot_arc(&a).unwrap();
        assert!(
            Arc::ptr_eq(&slot_before, &slot_after),
            "config-only edit must reuse the SAME slot instance (warm backend survives)"
        );

        let _r2 = reg.resolve(&a).await.unwrap();
        assert_eq!(
            count.load(SeqCst),
            1,
            "no respawn: the warm backend was preserved across a config-only edit"
        );
        assert_eq!(
            reg.slot_arc(&a).unwrap().entry.load().model.as_deref(),
            Some("opus"),
            "the new model is live on the reused slot"
        );
    }

    fn single_entry_snapshot(entry: AgentEntry) -> RegistrySnapshot {
        RegistrySnapshot {
            billing_identities: vec![],
            default: entry.id.clone(),
            entries: vec![entry],
            allowed_cmds: vec!["fake-cmd".into()],
        }
    }

    async fn assert_spawn_frozen_edit_replaces_slot(
        label: &str,
        before: AgentEntry,
        after: AgentEntry,
    ) {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            single_entry_snapshot(before),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap();
        let agent = AgentId::parse("a").unwrap();

        let old = reg.resolve(&agent).await.unwrap();
        let slot_before = reg.slot_arc(&agent).unwrap();
        reg.apply(single_entry_snapshot(after)).await.unwrap();
        let slot_after = reg.slot_arc(&agent).unwrap();

        assert!(
            !Arc::ptr_eq(&slot_before, &slot_after),
            "{label} change must replace the spawn-frozen slot"
        );
        let new = reg.resolve(&agent).await.unwrap();
        assert_eq!(
            count.load(SeqCst),
            2,
            "{label} change must spawn a backend with the new configuration"
        );
        drop(new);
        drop(old);
        await_retired(&retired, 1).await;
    }

    #[tokio::test]
    async fn spawn_frozen_watchdog_mcp_and_delivery_edits_replace_backend() {
        let base = entry("a");

        let mut with_watchdog = base.clone();
        with_watchdog.watchdog = Some(WatchdogConfig {
            idle_timeout: Duration::from_secs(30),
            hard_wall_clock: Duration::from_secs(300),
        });
        assert_spawn_frozen_edit_replaces_slot("watchdog", base.clone(), with_watchdog).await;

        // `[agents.liveness]` is read into the backend's config at spawn, like the watchdog.
        let mut with_liveness = base.clone();
        with_liveness.liveness = Some(bridge_core::domain::AgentLivenessConfig {
            silence_cutoff: Some(bridge_core::turn_liveness::LivenessOverrideV1::Off),
            work_cutoff: None,
        });
        assert_spawn_frozen_edit_replaces_slot("liveness", base.clone(), with_liveness).await;

        let mcp = McpServerSpec {
            name: "repo-nav".into(),
            command: "repo-nav-mcp".into(),
            args: vec!["--cwd".into(), "{cwd}".into()],
            env: vec![],
        };
        let mut with_mcp = base.clone();
        with_mcp.mcp = vec![mcp.clone()];
        assert_spawn_frozen_edit_replaces_slot("mcp", base.clone(), with_mcp).await;

        let mut acp_delivery = base.clone();
        acp_delivery.mcp = vec![mcp.clone()];
        let mut native_delivery = acp_delivery.clone();
        native_delivery.mcp_delivery = McpDelivery::CodexNative;
        assert_spawn_frozen_edit_replaces_slot("mcp_delivery", acp_delivery, native_delivery).await;
    }

    #[tokio::test]
    async fn spawn_frozen_rename_new_sessions_edit_replaces_backend() {
        // The backend reads the option once, at spawn, so turning it on or off must not leave
        // the warm backend minting sessions under the old setting.
        let off = entry("a");
        let mut on = off.clone();
        on.rename_new_sessions = true;
        assert_spawn_frozen_edit_replaces_slot("rename_new_sessions on", off.clone(), on.clone())
            .await;
        assert_spawn_frozen_edit_replaces_slot("rename_new_sessions off", on, off).await;
    }

    #[tokio::test]
    async fn cmd_change_replaces_slot_and_retires_old() {
        // Req #2: a same-id cmd change is a NEW slot → the OLD instance must be
        // retired (retire-by-Arc-ptr identity, not id-set difference).
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            snapshot(&["a"]),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        let _r = reg.resolve(&a).await.unwrap(); // spawns OLD backend (cmd=fake-cmd)
        assert_eq!(count.load(SeqCst), 1);
        let slot_before = reg.slot_arc(&a).unwrap();

        // cmd change: new cmd → new slot. (allow the new cmd through validate)
        let mut snap = snapshot(&["a"]);
        snap.entries[0].cmd = Some("other-cmd".into());
        snap.allowed_cmds = vec!["fake-cmd".into(), "other-cmd".into()];
        reg.apply(snap).await.unwrap();

        let slot_after = reg.slot_arc(&a).unwrap();
        assert!(
            !Arc::ptr_eq(&slot_before, &slot_after),
            "cmd change must produce a NEW slot instance"
        );
        // T5: retirement is detached and lease-draining. `_r` is still holding a
        // lease on the OLD slot, so retire() must NOT fire yet. Drop the lease, then
        // the detached task drains (leases==0) and retires the old backend.
        drop(_r);
        await_retired(&retired, 1).await;

        let _r2 = reg.resolve(&a).await.unwrap();
        assert_eq!(
            count.load(SeqCst),
            2,
            "resolve after a cmd change spawns a fresh backend"
        );
    }

    #[tokio::test]
    async fn base_url_change_replaces_slot() {
        // Task 15: an api-entry base_url change is part of the reuse-identity tuple,
        // so (like a cmd change) it produces a NEW slot and retires the OLD instance.
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            api_snap(),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap();
        let a = AgentId::parse("ollama").unwrap();

        let _r = reg.resolve(&a).await.unwrap(); // spawns OLD backend (base_url=http://h/v1)
        assert_eq!(count.load(SeqCst), 1);
        let slot_before = reg.slot_arc(&a).unwrap();

        // base_url change: new url → new slot.
        let mut snap = api_snap();
        snap.entries[0].base_url = Some("http://other/v1".into());
        reg.apply(snap).await.unwrap();

        let slot_after = reg.slot_arc(&a).unwrap();
        assert!(
            !Arc::ptr_eq(&slot_before, &slot_after),
            "base_url change must produce a NEW slot instance"
        );
        drop(_r);
        await_retired(&retired, 1).await;

        let _r2 = reg.resolve(&a).await.unwrap();
        assert_eq!(
            count.load(SeqCst),
            2,
            "resolve after a base_url change spawns a fresh backend"
        );
    }

    #[tokio::test]
    async fn remove_then_resolve_unknown() {
        // Req #3: removed slot leaves the live map; its backend gets retired.
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            snapshot(&["a", "b"]),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();
        let b = AgentId::parse("b").unwrap();

        let r = reg.resolve(&a).await.unwrap(); // warm "a"'s backend

        // new snapshot drops "a", keeps "b" (default must stay valid).
        let snap = snapshot(&["b"]);
        reg.apply(snap).await.unwrap();

        match reg.resolve(&a).await {
            Err(BridgeError::UnknownAgent { id }) => assert_eq!(id, "a"),
            other => panic!("expected UnknownAgent, got {:?}", other.err()),
        }
        assert!(
            reg.slot_arc(&a).is_none(),
            "removed slot must be absent from the live map"
        );
        // T5: detached drain — drop the lease, then the removed backend retires.
        drop(r);
        await_retired(&retired, 1).await;
        // "b" still resolvable.
        let _ = reg.resolve(&b).await.unwrap();
    }

    #[tokio::test]
    async fn apply_validates() {
        let reg = Registry::new(
            snapshot(&["a"]),
            counting_spawn(Arc::new(AtomicUsize::new(0)), 0),
        )
        .unwrap();

        // duplicate ids
        let mut dup = snapshot(&["a"]);
        dup.entries.push(entry("a"));
        match reg.apply(dup).await {
            Err(BridgeError::ConfigInvalid { reason }) => {
                assert!(reason.contains("duplicate"), "got: {reason}")
            }
            other => panic!("expected ConfigInvalid(duplicate), got {other:?}"),
        }

        // default not in entries
        let mut bad_default = snapshot(&["a"]);
        bad_default.default = AgentId::parse("ghost").unwrap();
        match reg.apply(bad_default).await {
            Err(BridgeError::ConfigInvalid { reason }) => {
                assert!(reason.contains("default"), "got: {reason}")
            }
            other => panic!("expected ConfigInvalid(default), got {other:?}"),
        }

        // cmd not in allowed_cmds
        let mut bad_cmd = snapshot(&["a"]);
        bad_cmd.entries[0].cmd = Some("evil".into());
        match reg.apply(bad_cmd).await {
            Err(BridgeError::ConfigInvalid { reason }) => {
                assert!(reason.contains("cmd not allowed"), "got: {reason}")
            }
            other => panic!("expected ConfigInvalid(cmd), got {other:?}"),
        }

        // the failed applies left the original state intact
        assert!(reg.slot_arc(&AgentId::parse("a").unwrap()).is_some());
    }

    #[tokio::test]
    async fn apply_is_idempotent() {
        // Applying the same snapshot twice keeps the warm slot (no respawn, no
        // retire of the kept slot).
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            snapshot(&["a"]),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        let _r = reg.resolve(&a).await.unwrap(); // warm backend
        let slot0 = reg.slot_arc(&a).unwrap();

        reg.apply(snapshot(&["a"])).await.unwrap();
        let slot1 = reg.slot_arc(&a).unwrap();
        assert!(Arc::ptr_eq(&slot0, &slot1), "first re-apply keeps the slot");

        reg.apply(snapshot(&["a"])).await.unwrap();
        let slot2 = reg.slot_arc(&a).unwrap();
        assert!(
            Arc::ptr_eq(&slot1, &slot2),
            "second re-apply keeps the slot"
        );

        let _r2 = reg.resolve(&a).await.unwrap();
        assert_eq!(
            count.load(SeqCst),
            1,
            "no respawn across idempotent applies"
        );
        assert_eq!(retired.load(SeqCst), 0, "kept slot is never retired");
    }

    #[tokio::test]
    async fn registry_drain_refuses_before_backend_retire() {
        let (backend, exposures, retired) = refusing_backend();
        let slot = Slot::new(entry("a"));
        assert!(slot.backend.set(backend).is_ok());

        Registry::spawn_retirement(slot, Duration::ZERO);
        await_counter("flight exposure", &exposures, 1).await;
        assert_eq!(retired.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn registry_invalidation_refuses_before_backend_retire() {
        let (backend, exposures, retired) = refusing_backend();
        let registry = Registry::new(snapshot(&["a"]), fixed_spawn(backend)).unwrap();
        let id = AgentId::parse("a").unwrap();
        drop(registry.resolve(&id).await.unwrap());

        registry.invalidate(&id).await;
        await_counter("flight exposure", &exposures, 1).await;
        assert_eq!(retired.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn registry_reload_refuses_before_backend_retire() {
        let (backend, exposures, retired) = refusing_backend();
        let registry = Registry::new(snapshot(&["a"]), fixed_spawn(backend)).unwrap();
        let id = AgentId::parse("a").unwrap();
        drop(registry.resolve(&id).await.unwrap());
        let mut desired = snapshot(&["a"]);
        desired.entries[0].cmd = Some("other-cmd".into());
        desired.allowed_cmds.push("other-cmd".into());

        registry.apply(desired).await.unwrap();
        await_counter("flight exposure", &exposures, 1).await;
        assert_eq!(retired.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn registry_keyed_retirement_refuses_before_backend_retire() {
        let (backend, exposures, retired) = refusing_backend();
        let slot = Slot::new(entry("a"));
        let keyed = KeyedBackendCell::new();
        assert!(keyed.backend.set(backend).is_ok());

        Registry::spawn_keyed_retirement(slot, keyed, Duration::ZERO);
        await_counter("flight exposure", &exposures, 1).await;
        assert_eq!(retired.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn registry_resolve_race_loss_refuses_before_backend_retire() {
        let (first_backend, exposures, retired) = refusing_backend();
        let second_backend: Arc<dyn AgentBackend> = Arc::new(FakeBackend {
            retired: Arc::new(AtomicUsize::new(0)),
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let started_tx = Arc::new(StdMutex::new(Some(started_tx)));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let release_rx = Arc::new(StdMutex::new(Some(release_rx)));
        let spawn: SpawnFn = {
            let calls = calls.clone();
            let started_tx = started_tx.clone();
            let release_rx = release_rx.clone();
            Arc::new(move |_entry| {
                let call = calls.fetch_add(1, SeqCst);
                let first_backend = first_backend.clone();
                let second_backend = second_backend.clone();
                let started_tx = started_tx.clone();
                let release_rx = release_rx.clone();
                let started_tx = started_tx.lock().unwrap().take();
                let release_rx = release_rx.lock().unwrap().take();
                Box::pin(async move {
                    if call == 0 {
                        started_tx.unwrap().send(()).unwrap();
                        release_rx.unwrap().await.unwrap();
                        Ok(first_backend)
                    } else {
                        Ok(second_backend)
                    }
                })
            })
        };
        let registry = Arc::new(Registry::new(snapshot(&["a"]), spawn).unwrap());
        let id = AgentId::parse("a").unwrap();
        let old_slot = registry.slot_arc(&id).unwrap();
        let resolving = {
            let registry = registry.clone();
            let id = id.clone();
            tokio::spawn(async move { registry.resolve(&id).await })
        };
        started_rx.await.unwrap();
        let mut desired = snapshot(&["a"]);
        desired.entries[0].cmd = Some("other-cmd".into());
        desired.allowed_cmds.push("other-cmd".into());
        registry.apply(desired).await.unwrap();
        // Wait for `spawn_retirement` to finish its empty-slot drain before releasing the late
        // initializer so `resolve`'s race-loss cleanup path is unambiguously what runs.
        yield_until("old slot retirement drained empty cell", || {
            old_slot.retirement_finished.load(SeqCst)
        })
        .await;
        release_tx.send(()).unwrap();

        drop(resolving.await.unwrap().unwrap());
        await_counter("race-loss flight exposure", &exposures, 1).await;
        assert_eq!(calls.load(SeqCst), 2);
        assert_eq!(retired.load(SeqCst), 0);
    }

    // --- Task 5: lease-draining detached retirement ---------------------------

    #[tokio::test]
    async fn retirement_waits_for_leases_then_retires() {
        // A resolve that wins the race holds a live lease. apply() removes the
        // slot: it marks it retired synchronously but must NOT retire() the backend
        // while the lease is alive. Once the Resolved is dropped (leases→0), the
        // detached task drains and retire() fires.
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            snapshot(&["a", "b"]),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        let held = reg.resolve(&a).await.unwrap(); // lease alive on "a"
        assert_eq!(reg.lease_count(&a), 1);

        reg.apply(snapshot(&["b"])).await.unwrap(); // removes "a"

        // Give the detached task room to (incorrectly) run; it must block on the lease.
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            retired.load(SeqCst),
            0,
            "retire() must NOT fire while a lease is still held"
        );

        drop(held); // leases → 0, notify wakes the drain task
        await_retired(&retired, 1).await;
    }

    #[tokio::test]
    async fn retirement_grace_forces_retire() {
        // A lease is held and never dropped. With a short grace override, the
        // detached task hits its deadline and force-retires anyway.
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::with_grace(
            snapshot(&["a", "b"]),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
            std::time::Duration::from_millis(20),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        let held = reg.resolve(&a).await.unwrap(); // lease alive, never dropped
        let old_slot = reg.slot_arc(&a).unwrap();
        assert_eq!(old_slot.leases.load(SeqCst), 1);

        reg.apply(snapshot(&["b"])).await.unwrap(); // removes "a"

        // Grace (20ms) elapses → retire() fires even though the lease is still held.
        await_retired(&retired, 1).await;
        assert_eq!(
            old_slot.leases.load(SeqCst),
            1,
            "lease was never released — retire was forced by the grace deadline"
        );
        drop(held);
    }

    #[tokio::test]
    async fn retirement_immediate_when_no_leases() {
        // Resolve-and-drop so leases==0, then apply removing "a": the drain task
        // sees leases==0 immediately and retires promptly.
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Registry::new(
            snapshot(&["a", "b"]),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap();
        let a = AgentId::parse("a").unwrap();

        drop(reg.resolve(&a).await.unwrap()); // warm + drop → leases==0
        assert_eq!(reg.lease_count(&a), 0);

        reg.apply(snapshot(&["b"])).await.unwrap(); // removes "a"
        await_retired(&retired, 1).await;
    }

    // --- Idle adapter retirement ([server] adapter_idle_ttl_secs) -------------
    //
    // Paused-clock tests: `sleep` auto-advances only once every runnable task (watcher, drain) has
    // parked, so each assertion observes a settled registry without wall-clock slack.

    const IDLE_TTL: Duration = Duration::from_millis(50);

    fn idle_registry(
        ids: &[&str],
        ttl: Duration,
        count: &Arc<AtomicUsize>,
        retired: &Arc<AtomicUsize>,
    ) -> Registry {
        Registry::new(
            snapshot(ids),
            counting_spawn_recording(count.clone(), 0, retired.clone()),
        )
        .unwrap()
        .with_idle_ttl(ttl)
    }

    /// Yield until `slot`'s idle watcher has exited. Bounded by iterations, not time, so it also
    /// proves the exit did not wait for a (paused) idle deadline.
    async fn assert_idle_watch_exits(slot: &Slot) {
        for _ in 0..1000 {
            if slot.idle_watch.get().is_some_and(|w| w.is_finished()) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("idle watcher outlived its retired slot");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_retirement_retires_backend_after_last_lease_drops() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = idle_registry(&["a"], IDLE_TTL, &count, &retired);
        let a = AgentId::parse("a").unwrap();

        let first = reg.resolve(&a).await.unwrap();
        assert_eq!(count.load(SeqCst), 1);
        let idle_slot = reg.slot_arc(&a).unwrap();
        drop(first);

        tokio::time::sleep(IDLE_TTL * 2).await;
        assert_eq!(retired.load(SeqCst), 1, "the idle backend is retired once");
        assert!(idle_slot.retired.load(SeqCst));
        assert!(
            !Arc::ptr_eq(&idle_slot, &reg.slot_arc(&a).unwrap()),
            "a cold slot replaced the idle one"
        );
        assert_idle_watch_exits(&idle_slot).await;

        let fresh = reg.resolve(&a).await.unwrap();
        assert_eq!(
            count.load(SeqCst),
            2,
            "the next resolve spawns a fresh backend"
        );
        assert!(!fresh.lease.is_retired());
        assert_eq!(retired.load(SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_retirement_does_not_fire_while_a_lease_is_held() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = idle_registry(&["a"], IDLE_TTL, &count, &retired);
        let a = AgentId::parse("a").unwrap();

        let held = reg.resolve(&a).await.unwrap();
        tokio::time::sleep(IDLE_TTL * 4).await;
        assert_eq!(
            retired.load(SeqCst),
            0,
            "retire() must never fire while a lease is held"
        );
        assert_eq!(count.load(SeqCst), 1);
        assert!(!held.lease.is_retired());

        // The watcher was parked, not gone: the idle clock starts at the drop.
        drop(held);
        tokio::time::sleep(IDLE_TTL * 2).await;
        assert_eq!(retired.load(SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn lease_reacquired_inside_idle_window_resets_the_clock() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = idle_registry(&["a"], IDLE_TTL, &count, &retired);
        let a = AgentId::parse("a").unwrap();
        let ms = Duration::from_millis;

        drop(reg.resolve(&a).await.unwrap()); // t=0: clock starts, deadline t=50
        tokio::time::sleep(ms(30)).await;
        drop(reg.resolve(&a).await.unwrap()); // t=30: used and released, deadline t=80
        tokio::time::sleep(ms(30)).await;
        assert_eq!(
            retired.load(SeqCst),
            0,
            "t=60 is past the original deadline"
        );

        let again = reg.resolve(&a).await.unwrap(); // t=60: held across t=80
        tokio::time::sleep(ms(40)).await;
        assert_eq!(retired.load(SeqCst), 0, "t=100 with a lease held");
        assert_eq!(count.load(SeqCst), 1);

        drop(again); // t=100: clock restarts, deadline t=150
        tokio::time::sleep(ms(30)).await;
        assert_eq!(
            retired.load(SeqCst),
            0,
            "t=130 is inside the restarted window"
        );
        tokio::time::sleep(ms(30)).await;
        assert_eq!(
            retired.load(SeqCst),
            1,
            "t=160: one full idle TTL after the last drop"
        );
        assert_eq!(count.load(SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_ttl_zero_disables_idle_retirement() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = idle_registry(&["a"], Duration::ZERO, &count, &retired);
        let a = AgentId::parse("a").unwrap();

        let first = reg.resolve(&a).await.unwrap();
        let first_backend = first.backend.clone();
        drop(first);
        tokio::time::sleep(Duration::from_secs(3600)).await;

        assert_eq!(retired.load(SeqCst), 0);
        assert!(
            reg.slot_arc(&a).unwrap().idle_watch.get().is_none(),
            "no watcher is started when idle retirement is disabled"
        );
        let again = reg.resolve(&a).await.unwrap();
        assert_eq!(count.load(SeqCst), 1);
        assert!(Arc::ptr_eq(&first_backend, &again.backend));
    }

    /// An idle registry whose watcher parks at `at` on its FIRST arrival there, holding the writer
    /// lock: `arrived` fires when it gets there and it resumes on `release`.
    fn seam_gated_idle_registry(
        at: IdleSeam,
        count: &Arc<AtomicUsize>,
        retired: &Arc<AtomicUsize>,
    ) -> (Arc<Registry>, Arc<Notify>, Arc<Notify>) {
        let arrived = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let hook: IdleSeamHook = {
            let (arrived, release) = (arrived.clone(), release.clone());
            let armed = AtomicBool::new(true);
            Arc::new(move |seam| -> BoxFuture<'static, ()> {
                if seam != at || !armed.swap(false, SeqCst) {
                    return Box::pin(async {});
                }
                arrived.notify_one();
                let release = release.clone();
                Box::pin(async move { release.notified().await })
            })
        };
        let mut reg = idle_registry(&["a"], IDLE_TTL, count, retired);
        reg.idle_seam_hook = Some(hook);
        (Arc::new(reg), arrived, release)
    }

    async fn yield_until(label: &str, done: impl Fn() -> bool) {
        for _ in 0..1000 {
            if done() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("never reached: {label}");
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_resolve_during_idle_retirement_never_returns_a_retired_lease() {
        let a = AgentId::parse("a").unwrap();

        // Order 1: the watcher has claimed the idle slot but not yet swapped it out. A resolve that
        // loads the still-mapped slot and leases it must see the claim, wait for the verdict, and
        // return a live lease on the replacement.
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let (reg, arrived, release) =
            seam_gated_idle_registry(IdleSeam::AfterClaim, &count, &retired);
        drop(reg.resolve(&a).await.unwrap());
        let idle_slot = reg.slot_arc(&a).unwrap();
        let idle_backend = idle_slot.backend.get().unwrap().clone();
        arrived.notified().await;
        assert!(idle_slot.idle_retiring.load(SeqCst));
        assert!(
            Arc::ptr_eq(&idle_slot, &reg.slot_arc(&a).unwrap()),
            "the swap is still pending"
        );

        let leased_before = idle_slot.lease_acquisitions.load(SeqCst);
        let racer = {
            let (reg, a) = (reg.clone(), a.clone());
            tokio::spawn(async move { reg.resolve(&a).await })
        };
        yield_until("racer leased the claimed slot and backed off", || {
            idle_slot.lease_acquisitions.load(SeqCst) > leased_before
                && idle_slot.leases.load(SeqCst) == 0
        })
        .await;
        release.notify_one();

        let resolved = racer.await.unwrap().unwrap();
        assert!(
            !resolved.lease.is_retired(),
            "order 1: resolve returned a retired lease"
        );
        let mapped = reg.slot_arc(&a).unwrap();
        assert!(!Arc::ptr_eq(&mapped, &idle_slot));
        assert!(
            Arc::ptr_eq(mapped.backend.get().unwrap(), &resolved.backend),
            "order 1: the returned backend is the mapped one"
        );
        assert!(!Arc::ptr_eq(&idle_backend, &resolved.backend));
        assert_eq!(count.load(SeqCst), 2);
        await_retired(&retired, 1).await;
        assert_eq!(retired.load(SeqCst), 1, "only the idle backend retires");
        drop(resolved);

        // Order 2: the TTL has expired and the watcher holds the writer lock but has not claimed
        // yet. A resolve that leases the slot now must make the claim fail: no retirement, and the
        // lease stays live on the still-mapped slot.
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let (reg, arrived, release) =
            seam_gated_idle_registry(IdleSeam::BeforeClaim, &count, &retired);
        drop(reg.resolve(&a).await.unwrap());
        let idle_slot = reg.slot_arc(&a).unwrap();
        arrived.notified().await;
        let held = reg.resolve(&a).await.unwrap();
        release.notify_one();
        tokio::time::sleep(IDLE_TTL * 4).await;

        assert!(
            !held.lease.is_retired(),
            "order 2: resolve returned a retired lease"
        );
        assert!(
            !idle_slot.idle_retiring.load(SeqCst),
            "the claim was withdrawn"
        );
        let mapped = reg.slot_arc(&a).unwrap();
        assert!(Arc::ptr_eq(&mapped, &idle_slot));
        assert!(
            Arc::ptr_eq(mapped.backend.get().unwrap(), &held.backend),
            "order 2: the returned backend is the mapped one"
        );
        assert_eq!(retired.load(SeqCst), 0);
        assert_eq!(count.load(SeqCst), 1);

        drop(held);
        tokio::time::sleep(IDLE_TTL * 2).await;
        assert_eq!(
            retired.load(SeqCst),
            1,
            "the watcher kept watching and retires once idle"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn lease_round_trip_at_the_claim_seam_restarts_the_idle_clock() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let (reg, arrived, release) =
            seam_gated_idle_registry(IdleSeam::BeforeClaim, &count, &retired);
        let a = AgentId::parse("a").unwrap();
        let ms = Duration::from_millis;

        drop(reg.resolve(&a).await.unwrap());
        let idle_slot = reg.slot_arc(&a).unwrap();
        // The TTL has expired; the watcher holds the writer lock right before its claim.
        arrived.notified().await;
        // A complete acquire-and-drop round trip at that seam leaves `leases == 0`.
        drop(reg.resolve(&a).await.unwrap());
        let dropped_at = tokio::time::Instant::now();
        release.notify_one();

        tokio::time::sleep_until(dropped_at + IDLE_TTL - ms(1)).await;
        assert_eq!(
            retired.load(SeqCst),
            0,
            "the round trip restarted the clock"
        );
        assert!(
            Arc::ptr_eq(&idle_slot, &reg.slot_arc(&a).unwrap()),
            "the used slot stays mapped for a full TTL after the drop"
        );
        tokio::time::sleep_until(dropped_at + IDLE_TTL + ms(1)).await;
        assert_eq!(retired.load(SeqCst), 1);
        assert_eq!(count.load(SeqCst), 1);
    }

    /// Real parallelism on top of the deterministic orderings above: every returned lease stays
    /// live and mapped, and every spawned backend is retired exactly once at quiescence.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_resolves_against_a_tiny_idle_ttl_keep_every_lease_live() {
        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let reg = Arc::new(idle_registry(
            &["a"],
            Duration::from_millis(1),
            &count,
            &retired,
        ));
        let a = AgentId::parse("a").unwrap();

        let workers: Vec<_> = (0..4u64)
            .map(|worker| {
                let reg = reg.clone();
                let a = a.clone();
                tokio::spawn(async move {
                    for i in 0..150u64 {
                        let resolved = reg.resolve(&a).await.unwrap();
                        assert!(
                            !resolved.lease.is_retired(),
                            "worker {worker} iteration {i}: resolve returned a retired lease"
                        );
                        let mapped = reg.slot_arc(&a).unwrap();
                        let mapped_backend = mapped
                            .backend
                            .get()
                            .expect("the leased slot is still mapped and spawned");
                        assert!(
                            Arc::ptr_eq(mapped_backend, &resolved.backend),
                            "worker {worker} iteration {i}: backend is not the mapped one"
                        );
                        drop(resolved);
                        // Stagger so the slot regularly idles past the TTL while peers resolve.
                        tokio::time::sleep(Duration::from_micros((worker + i) % 4 * 700)).await;
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.await.unwrap();
        }

        // Quiescent: the last spawned backend idles out too, and none is retired twice.
        let spawned = count.load(SeqCst);
        await_counter("idle retirement", &retired, spawned).await;
        assert_eq!(retired.load(SeqCst), spawned);
    }

    #[tokio::test(start_paused = true)]
    async fn apply_or_invalidate_during_idle_window_retires_exactly_once() {
        for via_apply in [false, true] {
            let count = Arc::new(AtomicUsize::new(0));
            let retired = Arc::new(AtomicUsize::new(0));
            let reg = idle_registry(&["a"], IDLE_TTL, &count, &retired);
            let a = AgentId::parse("a").unwrap();

            drop(reg.resolve(&a).await.unwrap());
            let old_slot = reg.slot_arc(&a).unwrap();
            tokio::time::sleep(IDLE_TTL / 2).await;
            assert!(
                old_slot.idle_watch.get().is_some_and(|w| !w.is_finished()),
                "via_apply={via_apply}: watcher is inside its idle window"
            );

            if via_apply {
                let mut desired = snapshot(&["a"]);
                desired.entries[0].cmd = Some("other-cmd".into());
                desired.allowed_cmds.push("other-cmd".into());
                reg.apply(desired).await.unwrap();
            } else {
                reg.invalidate(&a).await;
            }
            assert_idle_watch_exits(&old_slot).await;

            tokio::time::sleep(IDLE_TTL * 4).await;
            assert_eq!(
                retired.load(SeqCst),
                1,
                "via_apply={via_apply}: the replaced backend is retired exactly once"
            );
            assert!(
                reg.slot_arc(&a).unwrap().idle_watch.get().is_none(),
                "via_apply={via_apply}: the cold replacement has no watcher until it spawns"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_retirement_covers_effect_keyed_bound_backends() {
        use bridge_core::diagnostics::NoopDiagnosticObserver;
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };

        let count = Arc::new(AtomicUsize::new(0));
        let retired = Arc::new(AtomicUsize::new(0));
        let spawn: BoundObservedSpawnFn = {
            let count = count.clone();
            let retired = retired.clone();
            Arc::new(move |_entry, _effect, _observer| {
                count.fetch_add(1, SeqCst);
                let retired = retired.clone();
                Box::pin(
                    async move { Ok(Arc::new(FakeBackend { retired }) as Arc<dyn AgentBackend>) },
                )
            })
        };
        let mut initial = snapshot(&["a"]);
        initial.entries[0].mcp_delivery = McpDelivery::CodexNative;
        let registry = Registry::new_bound_observed(initial, spawn)
            .unwrap()
            .with_idle_ttl(IDLE_TTL);
        let id = AgentId::parse("a").unwrap();

        for cwd in ["/repo-a", "/repo-b"] {
            let bound = registry.bind_entry_use(&id).unwrap();
            let bundle = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
                entry: &bound.entry,
                overrides: None,
                node: PolicyNodeRefV1::from_node_id(0, "node"),
                logical_session: FrozenProviderLogicalSessionV1::Execute {
                    candidate_ordinal: 0,
                },
                checkout: freeze_direct_checkout_v1(bridge_core::SessionCwd::parse(cwd).unwrap()),
                provider_effect_key: None,
            })
            .unwrap();
            registry
                .resolve_bound(
                    &bound,
                    &bundle.bound,
                    Arc::new(NoopDiagnosticObserver::default()),
                )
                .await
                .unwrap();
        }
        assert_eq!(count.load(SeqCst), 2, "one process per frozen effect");

        tokio::time::sleep(IDLE_TTL * 2).await;
        assert_eq!(
            retired.load(SeqCst),
            2,
            "both effect-keyed processes retire with the idle slot"
        );
        let fresh = registry.bind_entry_use(&id).unwrap();
        assert!(!fresh.lease.is_retired());
    }

    #[tokio::test]
    async fn observed_resolve_reports_reuse_and_does_not_retain_initializer_observer() {
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let seen_observers = Arc::new(std::sync::Mutex::new(Vec::<
            std::sync::Weak<dyn DiagnosticObserver>,
        >::new()));
        let spawn: ObservedSpawnFn = {
            let spawn_count = spawn_count.clone();
            let seen_observers = seen_observers.clone();
            Arc::new(move |_entry, observer| {
                spawn_count.fetch_add(1, SeqCst);
                seen_observers
                    .lock()
                    .unwrap()
                    .push(Arc::downgrade(&observer));
                Box::pin(async move {
                    drop(observer);
                    Ok(Arc::new(FakeBackend {
                        retired: Arc::new(AtomicUsize::new(0)),
                    }) as Arc<dyn AgentBackend>)
                })
            })
        };
        let registry = Registry::new_observed(snapshot(&["a"]), spawn).unwrap();
        let id = AgentId::parse("a").unwrap();

        let first = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
        let first_dyn: Arc<dyn DiagnosticObserver> = first.clone();
        let first_resolved = registry
            .resolve_observed(&id, first_dyn.clone())
            .await
            .unwrap();
        let first_events = first.snapshot().await;
        assert_eq!(first_events.len(), 2);
        assert_eq!(first_events[0].transition().status(), PhaseStatus::Started);
        assert_eq!(
            first_events[1].transition().status(),
            PhaseStatus::Completed
        );
        assert!(first_events[1].transition().code().is_none());
        drop(first_resolved);
        drop(first_dyn);
        drop(first);
        assert!(
            seen_observers.lock().unwrap()[0].upgrade().is_none(),
            "the cached backend/registry must not retain its initialization observer"
        );

        let cached = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
        let cached_resolved = registry
            .resolve_observed(&id, cached.clone())
            .await
            .unwrap();
        let cached_events = cached.snapshot().await;
        assert_eq!(cached_events.len(), 2);
        assert!(cached_events
            .iter()
            .all(|event| event.transition().phase() == DiagnosticPhase::Resolve));
        assert_eq!(
            cached_events[1]
                .transition()
                .code()
                .expect("cached completion code")
                .as_str(),
            "backend.reused"
        );
        assert_eq!(spawn_count.load(SeqCst), 1);
        drop(cached_resolved);
    }

    struct RejectingObserver;

    #[async_trait::async_trait]
    impl DiagnosticObserver for RejectingObserver {
        async fn record(
            &self,
            _event: bridge_core::diagnostics::DiagnosticEvent,
        ) -> Result<(), BridgeError> {
            Err(BridgeError::StoreFailure)
        }
    }

    #[tokio::test]
    async fn observer_failure_prevents_resolution_before_spawn() {
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let registry =
            Registry::new(snapshot(&["a"]), counting_spawn(spawn_count.clone(), 0)).unwrap();
        let error = registry
            .resolve_observed(&AgentId::parse("a").unwrap(), Arc::new(RejectingObserver))
            .await
            .err()
            .expect("observer failure must abort resolution");
        assert_eq!(error, BridgeError::StoreFailure);
        assert_eq!(spawn_count.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn concurrent_resolve_waiter_reports_backend_reused() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
        let spawn: ObservedSpawnFn = {
            let started_tx = started_tx.clone();
            let release_rx = release_rx.clone();
            Arc::new(move |_entry, _observer| {
                let started_tx = started_tx.lock().unwrap().take();
                let release_rx = release_rx.lock().unwrap().take();
                Box::pin(async move {
                    started_tx.expect("one initializer").send(()).unwrap();
                    release_rx.expect("one initializer").await.unwrap();
                    Ok(Arc::new(FakeBackend {
                        retired: Arc::new(AtomicUsize::new(0)),
                    }) as Arc<dyn AgentBackend>)
                })
            })
        };
        let registry = Arc::new(Registry::new_observed(snapshot(&["a"]), spawn).unwrap());
        let id = AgentId::parse("a").unwrap();
        let initializer_observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());
        let waiter_observer = Arc::new(InMemoryDiagnosticObserver::new(8).unwrap());

        let initializer = {
            let registry = registry.clone();
            let id = id.clone();
            let observer = initializer_observer.clone();
            tokio::spawn(async move { registry.resolve_observed(&id, observer).await })
        };
        started_rx.await.unwrap();
        let waiter = {
            let registry = registry.clone();
            let id = id.clone();
            let observer = waiter_observer.clone();
            tokio::spawn(async move { registry.resolve_observed(&id, observer).await })
        };
        tokio::task::yield_now().await;
        release_tx.send(()).unwrap();
        drop(initializer.await.unwrap().unwrap());
        drop(waiter.await.unwrap().unwrap());

        assert!(initializer_observer
            .snapshot()
            .await
            .iter()
            .all(|event| event.transition().code().is_none()));
        let waiter_events = waiter_observer.snapshot().await;
        assert_eq!(waiter_events.len(), 2);
        assert_eq!(
            waiter_events[1]
                .transition()
                .code()
                .expect("waiter reuse code")
                .as_str(),
            "backend.reused"
        );
    }

    // (kind_change_forces_fresh_slot removed: AgentKind is single-variant (Acp) after
    // the bridge-claude retirement, so there is no 2nd kind to flip. It returns when a
    // 2nd kind (B1 ClaudeApi) re-expands the seam. The cmd/args/cwd/auth_method reuse-
    // identity is still covered by the other apply() tests.)

    #[tokio::test]
    async fn bind_entry_use_captures_atomic_entry_and_billing_generation_across_replacing_reload() {
        use bridge_core::accounting::BillingIdentityProviderV1;
        use bridge_core::routing::{BillingIdentityV1, BillingModeV1};

        let make_snap = |auth: &str, group: &str| {
            let mut e = entry("a");
            e.model = Some("m".into());
            e.auth_method = Some(auth.into());
            RegistrySnapshot {
                default: AgentId::parse("a").unwrap(),
                entries: vec![e],
                allowed_cmds: vec!["fake-cmd".into()],
                billing_identities: vec![BillingIdentityV1 {
                    agent: AgentId::parse("a").unwrap(),
                    effective_model: "m".into(),
                    billing_mode: BillingModeV1::Metered,
                    account_group: group.into(),
                }],
            }
        };

        let spawned_auths = Arc::new(StdMutex::new(Vec::<Option<String>>::new()));
        let spawn: ObservedSpawnFn = {
            let spawned_auths = Arc::clone(&spawned_auths);
            Arc::new(move |entry, _observer| {
                spawned_auths
                    .lock()
                    .unwrap()
                    .push(entry.auth_method.clone());
                Box::pin(async move {
                    Ok(Arc::new(FakeBackend {
                        retired: Arc::new(AtomicUsize::new(0)),
                    }) as Arc<dyn AgentBackend>)
                })
            })
        };

        let registry = Registry::new_observed(make_snap("auth-a", "acct-a"), spawn).unwrap();
        let id = AgentId::parse("a").unwrap();

        // Bind gen A BEFORE a replacing reload publishes gen B.
        let bound_a = registry.bind_entry_use(&id).expect("bind gen A");
        assert_eq!(
            bound_a
                .billing_snapshot()
                .and_then(|snap| snap.identity("a", Some("m")))
                .map(|b| b.account_group),
            Some("acct-a".into())
        );

        // Replacing reload (auth_method + account_group changed, same agent/model).
        registry.apply(make_snap("auth-b", "acct-b")).await.unwrap();

        // Resolving via `bound_a` must execute gen A (auth-a) matching its bound acct-a billing,
        // NOT gen B (auth-b).
        let resolved_a = registry
            .resolve_bound_entry(&bound_a, Arc::new(NoopDiagnosticObserver::default()))
            .await
            .unwrap();
        assert_eq!(resolved_a.entry.auth_method.as_deref(), Some("auth-a"));
        assert_eq!(
            spawned_auths.lock().unwrap().as_slice(),
            &[Some("auth-a".to_string())]
        );

        // `billing_snapshot_for_lease` refuses the retired gen A lease after replacing reload.
        assert!(matches!(
            registry.billing_snapshot_for_lease(&id, resolved_a.lease.as_ref()),
            Err(BridgeError::SessionExpired)
        ));
        drop(resolved_a);
        drop(bound_a);

        // Now resolve live gen B, then perform a config-only reload (same auth-b, new acct-c).
        let resolved_b = registry.resolve(&id).await.unwrap();
        assert_eq!(resolved_b.entry.auth_method.as_deref(), Some("auth-b"));
        registry.apply(make_snap("auth-b", "acct-c")).await.unwrap();

        // Config-only reload keeps the live slot alive and exposes the updated acct-c billing.
        let billing_c = registry
            .billing_snapshot_for_lease(&id, resolved_b.lease.as_ref())
            .expect("config-only reload preserves live slot lease")
            .expect("registry provides billing snapshot");
        assert_eq!(
            billing_c.identity("a", Some("m")).map(|b| b.account_group),
            Some("acct-c".into())
        );
    }

    #[tokio::test]
    async fn resolve_with_observer_does_not_return_torn_entry_when_replaced_during_completion_observer(
    ) {
        struct BlockingCompletionObserver {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }
        #[async_trait::async_trait]
        impl DiagnosticObserver for BlockingCompletionObserver {
            async fn record(
                &self,
                event: bridge_core::diagnostics::DiagnosticEvent,
            ) -> Result<(), BridgeError> {
                if event.transition().phase() == DiagnosticPhase::Resolve
                    && event.transition().status() == PhaseStatus::Completed
                {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                Ok(())
            }
        }

        let make_snap = |auth: &str| {
            let mut e = entry("a");
            e.auth_method = Some(auth.into());
            RegistrySnapshot {
                default: AgentId::parse("a").unwrap(),
                entries: vec![e],
                allowed_cmds: vec!["fake-cmd".into()],
                billing_identities: vec![],
            }
        };
        let spawn: ObservedSpawnFn = Arc::new(|_, _| {
            Box::pin(async {
                Ok(Arc::new(FakeBackend {
                    retired: Arc::new(AtomicUsize::new(0)),
                }) as Arc<dyn AgentBackend>)
            })
        });
        let registry = Arc::new(Registry::new_observed(make_snap("auth-a"), spawn).unwrap());
        let id = AgentId::parse("a").unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let observer = Arc::new(BlockingCompletionObserver {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });

        let reg_clone = Arc::clone(&registry);
        let id_clone = id.clone();
        let resolve_task = tokio::spawn(async move {
            reg_clone
                .resolve_observed(&id_clone, observer)
                .await
                .unwrap()
        });

        entered.notified().await;
        // Replace slot A with slot B while `resolve_with_observer` is paused in `observe_resolve(Completed)`.
        registry.apply(make_snap("auth-b")).await.unwrap();
        release.notify_one();

        let resolved = resolve_task.await.unwrap();
        assert_eq!(
            resolved.entry.auth_method.as_deref(),
            Some("auth-a"),
            "resolved entry must match the leased slot A, never the replacement slot B"
        );
        assert!(resolved.lease.is_retired());
    }

    #[tokio::test]
    async fn ordinary_resolver_does_not_retire_backend_still_leased_by_bound_attempt() {
        let make_snap = |auth: &str| {
            let mut e = entry("a");
            e.auth_method = Some(auth.into());
            RegistrySnapshot {
                default: AgentId::parse("a").unwrap(),
                entries: vec![e],
                allowed_cmds: vec!["fake-cmd".into()],
                billing_identities: vec![],
            }
        };
        let retired_a = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let spawn: ObservedSpawnFn = {
            let retired_a = Arc::clone(&retired_a);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Arc::new(move |e, _| {
                let retired_a = Arc::clone(&retired_a);
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    if e.auth_method.as_deref() == Some("auth-a") {
                        entered.notify_one();
                        release.notified().await;
                        Ok(Arc::new(FakeBackend { retired: retired_a }) as Arc<dyn AgentBackend>)
                    } else {
                        Ok(Arc::new(FakeBackend {
                            retired: Arc::new(AtomicUsize::new(0)),
                        }) as Arc<dyn AgentBackend>)
                    }
                })
            })
        };
        let registry = Arc::new(Registry::new_observed(make_snap("auth-a"), spawn).unwrap());
        let id = AgentId::parse("a").unwrap();

        // Bound attempt pins slot A before reload.
        let bound_a = registry.bind_entry_use(&id).expect("bind gen A");

        // Ordinary resolver enters gen-A initializer first, while bound attempt joins it.
        let ordinary_task = {
            let reg = Arc::clone(&registry);
            let id = id.clone();
            tokio::spawn(async move { reg.resolve(&id).await.unwrap() })
        };
        entered.notified().await;
        let bound_task = {
            let reg = Arc::clone(&registry);
            tokio::spawn(async move {
                let resolved = reg
                    .resolve_bound_entry(&bound_a, Arc::new(NoopDiagnosticObserver::default()))
                    .await
                    .unwrap();
                (bound_a, resolved)
            })
        };
        tokio::task::yield_now().await;

        // Replace A with B while both resolvers wait on A's OnceCell initializer.
        registry.apply(make_snap("auth-b")).await.unwrap();
        release.notify_one();

        let ordinary = ordinary_task.await.unwrap();
        assert_eq!(ordinary.entry.auth_method.as_deref(), Some("auth-b"));
        let (bound_a, resolved_a) = bound_task.await.unwrap();
        assert_eq!(resolved_a.entry.auth_method.as_deref(), Some("auth-a"));

        // Yield several times: gen-A backend MUST NOT have been retired while bound_a/resolved_a hold leases!
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            retired_a.load(SeqCst),
            0,
            "ordinary resolver must not prematurely retire gen-A backend while bound lease is held"
        );

        // Once bound leases drop, spawn_retirement drains and retires gen-A cleanly.
        drop(resolved_a);
        drop(bound_a);
        tokio::time::timeout(Duration::from_secs(2), async {
            while retired_a.load(SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("gen-A backend retires once bound leases drop");
    }

    #[tokio::test]
    async fn invalidate_bound_entry_does_not_retire_healthy_replacement_slot() {
        let make_snap = |auth: &str| {
            let mut e = entry("a");
            e.auth_method = Some(auth.into());
            RegistrySnapshot {
                default: AgentId::parse("a").unwrap(),
                entries: vec![e],
                allowed_cmds: vec!["fake-cmd".into()],
                billing_identities: vec![],
            }
        };
        let retired_b = Arc::new(AtomicUsize::new(0));
        let spawn: ObservedSpawnFn = {
            let retired_b = Arc::clone(&retired_b);
            Arc::new(move |e, _| {
                let retired_b = Arc::clone(&retired_b);
                Box::pin(async move {
                    let counter = if e.auth_method.as_deref() == Some("auth-b") {
                        retired_b
                    } else {
                        Arc::new(AtomicUsize::new(0))
                    };
                    Ok(Arc::new(FakeBackend { retired: counter }) as Arc<dyn AgentBackend>)
                })
            })
        };
        let registry = Registry::new_observed(make_snap("auth-a"), spawn).unwrap();
        let id = AgentId::parse("a").unwrap();

        let bound_a = registry.bind_entry_use(&id).expect("bind gen A");
        registry.apply(make_snap("auth-b")).await.unwrap();
        let resolved_b = registry.resolve(&id).await.unwrap();
        assert!(!resolved_b.lease.is_retired());

        // Invalidating stale bound_a must be a no-op and must NOT retire healthy slot B.
        registry.invalidate_bound_entry(&bound_a).await;
        assert!(
            !resolved_b.lease.is_retired(),
            "stale gen-A invalidation must not retire replacement slot B"
        );
        assert_eq!(retired_b.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn resolve_bound_refuses_drained_slot_for_shared_and_effect_keyed_cells() {
        use bridge_core::diagnostics::NoopDiagnosticObserver;
        use bridge_core::execution_policy::{
            freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
            PolicyNodeRefV1, ProviderFreezeInputV1,
        };

        for delivery in [McpDelivery::Acp, McpDelivery::CodexNative] {
            // Case A: slot drains before `resolve_bound` runs -> refuses SessionExpired with 0 spawns.
            let spawns = Arc::new(AtomicUsize::new(0));
            let retired = Arc::new(AtomicUsize::new(0));
            let spawn: BoundObservedSpawnFn = {
                let spawns = Arc::clone(&spawns);
                let retired = Arc::clone(&retired);
                Arc::new(move |_entry, _effect, _obs| {
                    let spawns = Arc::clone(&spawns);
                    let retired = Arc::clone(&retired);
                    Box::pin(async move {
                        spawns.fetch_add(1, SeqCst);
                        Ok(Arc::new(FakeBackend { retired }) as Arc<dyn AgentBackend>)
                    })
                })
            };
            let make_snap = |auth: &str| {
                let mut snap = snapshot(&["a"]);
                snap.entries[0].mcp_delivery = delivery;
                snap.entries[0].auth_method = Some(auth.into());
                snap
            };
            let registry = Registry::with_grace_bound_observed(
                make_snap("auth-a"),
                spawn,
                Duration::from_millis(10),
            )
            .unwrap();
            let id = AgentId::parse("a").unwrap();
            let old_slot = registry.slot_arc(&id).unwrap();
            let bound_a = registry.bind_entry_use(&id).expect("bind gen A");
            let frozen = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
                entry: &bound_a.entry,
                overrides: None,
                node: PolicyNodeRefV1::from_node_id(0, "node"),
                logical_session: FrozenProviderLogicalSessionV1::Execute {
                    candidate_ordinal: 0,
                },
                checkout: freeze_direct_checkout_v1(
                    bridge_core::SessionCwd::parse("/repo-a").unwrap(),
                ),
                provider_effect_key: None,
            })
            .unwrap();

            async fn await_flag(label: &str, flag: &AtomicBool) {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !flag.load(SeqCst) {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for: {label}"));
            }

            // Replace slot A and wait for the short retirement grace to expire while bound_a is paused.
            registry.apply(make_snap("auth-b")).await.unwrap();
            await_flag(
                "slot A retirement grace elapsed",
                &old_slot.retirement_finished,
            )
            .await;

            let err = registry
                .resolve_bound(
                    &bound_a,
                    &frozen.bound,
                    Arc::new(NoopDiagnosticObserver::default()),
                )
                .await
                .err()
                .expect("drained slot must refuse resolve_bound");
            assert!(
                matches!(err, BridgeError::SessionExpired),
                "expected SessionExpired for {delivery:?}, got {err:?}"
            );
            assert_eq!(
                spawns.load(SeqCst),
                0,
                "pre-drained slot must never spawn ({delivery:?})"
            );

            // Case B: slot drains mid-spawn -> late backend is retired exactly once and refused.
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let retired_late = Arc::new(AtomicUsize::new(0));
            let spawn_late: BoundObservedSpawnFn = {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                let retired_late = Arc::clone(&retired_late);
                Arc::new(move |_entry, _effect, _obs| {
                    let entered = Arc::clone(&entered);
                    let release = Arc::clone(&release);
                    let retired_late = Arc::clone(&retired_late);
                    Box::pin(async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(Arc::new(FakeBackend {
                            retired: retired_late,
                        }) as Arc<dyn AgentBackend>)
                    })
                })
            };
            let registry = Arc::new(
                Registry::with_grace_bound_observed(
                    make_snap("auth-a"),
                    spawn_late,
                    Duration::from_millis(10),
                )
                .unwrap(),
            );
            let old_slot = registry.slot_arc(&id).unwrap();
            let bound_a = registry.bind_entry_use(&id).expect("bind gen A");
            let frozen = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
                entry: &bound_a.entry,
                overrides: None,
                node: PolicyNodeRefV1::from_node_id(0, "node"),
                logical_session: FrozenProviderLogicalSessionV1::Execute {
                    candidate_ordinal: 0,
                },
                checkout: freeze_direct_checkout_v1(
                    bridge_core::SessionCwd::parse("/repo-a").unwrap(),
                ),
                provider_effect_key: None,
            })
            .unwrap();
            let reg_task = Arc::clone(&registry);
            let resolve_task = tokio::spawn(async move {
                let res = reg_task
                    .resolve_bound(
                        &bound_a,
                        &frozen.bound,
                        Arc::new(NoopDiagnosticObserver::default()),
                    )
                    .await;
                (bound_a, res)
            });
            entered.notified().await;
            registry.apply(make_snap("auth-b")).await.unwrap();
            await_flag(
                "slot A retirement grace elapsed mid-spawn",
                &old_slot.retirement_finished,
            )
            .await;
            release.notify_one();
            let (_bound_a, res) = resolve_task.await.unwrap();
            assert!(
                matches!(res, Err(BridgeError::SessionExpired)),
                "late spawn on drained slot must refuse SessionExpired ({delivery:?}), got {:?}",
                res.err()
            );
            assert_eq!(
                retired_late.load(SeqCst),
                1,
                "late spawn on drained slot must be retired exactly once ({delivery:?})"
            );

            // Case C: slot drains while `observe_resolve(Completed)` is paused -> both V1
            // `resolve_bound_entry` and V2 `resolve_bound` must refuse `SessionExpired` with
            // exactly one retirement.
            struct PauseOnCompletedObserver {
                entered: Arc<tokio::sync::Notify>,
                release: Arc<tokio::sync::Notify>,
            }
            #[async_trait::async_trait]
            impl DiagnosticObserver for PauseOnCompletedObserver {
                async fn record(
                    &self,
                    event: bridge_core::diagnostics::DiagnosticEvent,
                ) -> Result<(), BridgeError> {
                    if event.transition().status() == PhaseStatus::Completed {
                        self.entered.notify_one();
                        self.release.notified().await;
                    }
                    Ok(())
                }
            }

            for use_v1 in [false, true] {
                if use_v1 && matches!(delivery, McpDelivery::CodexNative) {
                    continue;
                }
                let retired_obs = Arc::new(AtomicUsize::new(0));
                let spawn_obs: BoundObservedSpawnFn = {
                    let retired_obs = Arc::clone(&retired_obs);
                    Arc::new(move |_entry, _effect, _obs| {
                        let retired_obs = Arc::clone(&retired_obs);
                        Box::pin(async move {
                            Ok(Arc::new(FakeBackend {
                                retired: retired_obs,
                            }) as Arc<dyn AgentBackend>)
                        })
                    })
                };
                let registry = Arc::new(
                    Registry::with_grace_bound_observed(
                        make_snap("auth-a"),
                        spawn_obs,
                        Duration::from_millis(10),
                    )
                    .unwrap(),
                );
                let old_slot = registry.slot_arc(&id).unwrap();
                let bound_a = registry.bind_entry_use(&id).expect("bind gen A");
                let frozen = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
                    entry: &bound_a.entry,
                    overrides: None,
                    node: PolicyNodeRefV1::from_node_id(0, "node"),
                    logical_session: FrozenProviderLogicalSessionV1::Execute {
                        candidate_ordinal: 0,
                    },
                    checkout: freeze_direct_checkout_v1(
                        bridge_core::SessionCwd::parse("/repo-a").unwrap(),
                    ),
                    provider_effect_key: None,
                })
                .unwrap();
                let obs_entered = Arc::new(tokio::sync::Notify::new());
                let obs_release = Arc::new(tokio::sync::Notify::new());
                let observer: Arc<dyn DiagnosticObserver> = Arc::new(PauseOnCompletedObserver {
                    entered: Arc::clone(&obs_entered),
                    release: Arc::clone(&obs_release),
                });
                let reg_task = Arc::clone(&registry);
                let task = tokio::spawn(async move {
                    let err = if use_v1 {
                        reg_task.resolve_bound_entry(&bound_a, observer).await.err()
                    } else {
                        reg_task
                            .resolve_bound(&bound_a, &frozen.bound, observer)
                            .await
                            .err()
                    };
                    (bound_a, err)
                });
                obs_entered.notified().await;
                registry.apply(make_snap("auth-b")).await.unwrap();
                await_flag(
                    "slot A retirement finished during Completed observer",
                    &old_slot.retirement_finished,
                )
                .await;
                await_retired(&retired_obs, 1).await;
                obs_release.notify_one();
                let (_bound_a, err) = task.await.unwrap();
                assert!(
                    matches!(err, Some(BridgeError::SessionExpired)),
                    "resolver must refuse SessionExpired after Completed observer drain (use_v1={use_v1}, {delivery:?}), got {err:?}"
                );
                assert_eq!(
                    retired_obs.load(SeqCst),
                    1,
                    "backend must be retired exactly once (use_v1={use_v1}, {delivery:?})"
                );
            }
        }
    }
}
