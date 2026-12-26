use crate::*;

pub(crate) fn open_serve_history_stores(
    cfg: &RegistryConfig,
    base: &Path,
) -> Result<ServeHistoryStores, BoxError> {
    match cfg.store.as_ref().map(|store| store.path.clone()) {
        Some(path) => {
            let store_path = {
                let path = Path::new(&path);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    base.join(path)
                }
            };
            let opened = SqliteStore::open_shared_history(&store_path).map_err(|error| {
                format!("serve: cannot open task/history store {store_path:?}: {error:?}")
            });
            #[cfg(test)]
            history_route_witness("Serve", "ConfiguredShared");
            let store = Arc::new(opened?);
            Ok((store.clone() as _, Ok(store as _)))
        }
        None => {
            let selection = bridge_store::sqlite::select_platform_history().map_err(|error| {
                format!(
                    "serve: cannot select owner-private store ({})",
                    error.reason.as_str()
                )
            })?;
            let path = selection.path().to_path_buf();
            let opened = selection.open_lifetime().map_err(|error| {
                format!("serve: cannot open owner-private store {path:?} ({error:?})")
            });
            #[cfg(test)]
            history_route_witness("Serve", "SelectedLifetime");
            let store = Arc::new(opened?);
            Ok((store.clone() as _, Ok(store as _)))
        }
    }
}

pub(crate) async fn serve_cmd(raw_args: &[String]) -> Result<(), BoxError> {
    // 1. Observability — install tracing subscriber (idempotent). serve-only default: WARN when
    //    `RUST_LOG` is unset, so startup warnings (e.g. a failed model probe) reach the operator.
    bridge_observ::init_serve();

    // 2. Configuration. `serve --config <path>` reads an EXPLICIT config (must already
    //    exist — an explicit path is a promise, so a missing one errors with an `init`
    //    hint). Bare `a2a-bridge` (or `serve` with no --config) reads ./a2a-bridge.toml,
    //    which must ALSO already exist (wave 3: neither form silently scaffolds a config
    //    anymore — `a2a-bridge init` is the only writer). The path is absolutised so
    //    workflow prompt + relative store paths resolve against the config's OWN
    //    directory, not the process CWD.
    let explicit_config = if raw_args.get(1).map(|s| s.as_str()) == Some("serve") {
        serve_config_flag(&raw_args[2..])?
    } else {
        None
    };
    let config_path = require_config_path(explicit_config)?;
    let config_path = std::fs::canonicalize(&config_path).map_err(|e| {
        format!(
            "a2a-bridge: cannot resolve config path {}: {e}",
            config_path.display()
        )
    })?;
    let validation = validate_config_file(
        &config_path,
        ExamplesPolicy::Off,
        &[],
        ValidationScope::Startup,
    )
    .map_err(|e| format!("serve: config validation failed: {e}"))?;
    for warning in validation.warnings {
        eprintln!("a2a-bridge serve: warning: {warning}");
    }

    // Increment A: ONE run identity + flock lease for the serve lifetime (the lease — held until this
    // process exits — is what a future run's `classify_sweep` reads to decide we're alive). serve is
    // long-running with NO END-sweep: per-backend `retire` reaps with the runtime alive, and the next
    // run's before-first-use recovery catches anything a crash leaves behind.
    let host = bridge_core::liveness::host_id();
    let instance_id = format!("{}-{}", std::process::id(), implement::nonce(8));
    let _lease = bridge_core::liveness::acquire_lease(&instance_id)
        .map_err(|e| format!("serve: acquire run lease: {e}"))?;
    let run = bridge_core::run_identity::RunHandle {
        instance_id,
        host: host.clone(),
        lease: _lease.path().to_string_lossy().to_string(),
        start: epoch_secs(),
    };

    // Parse once: runtime settings, registry/billing and governance share this value.
    let raw = std::fs::read_to_string(&config_path)?;
    let governance_config::ServedStartup {
        config: cfg,
        snapshot,
        policy: budget_policy,
    } = governance_config::served_startup(&raw)?;
    let worktree_cfg = resolve_worktree_runtime_cfg(&cfg).map_err(|e| format!("serve: {e}"))?;

    // 3. Build the policy engine FIRST so the SAME engine drives both the inbound
    //    server's permission decisions AND each backend's REVERSE
    //    `session/request_permission` decisions (threaded via `with_policy`), so
    //    the system applies one consistent permission policy in both directions.
    let policy = make_policy(&cfg.server);
    let perm_registry = PermissionRegistry::new();
    let perm_timeout = permission_timeout_ms(&cfg.server);

    // 4. SpawnFn — the registry's adapter factory. Lazily spawns a real AcpBackend
    //    per entry: it runs initialize → authenticate, owns the `Supervised` child
    //    for the backend's lifetime, and applies the configured mode/model after
    //    each `session/new`. `model`/`mode` here are the per-MINT FALLBACK; the
    //    per-session `configure_session` overrides them at dispatch (Task 6).
    //    Every backend registers its in-flight turns on the ONE heartbeat board the
    //    server's `TaskLiveness` RPC reads.
    let liveness_board = Arc::new(bridge_core::turn_liveness::TurnLivenessBoard::default());
    let spawn: BoundObservedSpawnFn = make_spawn_fn_with_liveness_board(
        Arc::clone(&policy) as Arc<dyn PolicyEngine>,
        config_path.clone(),
        run.clone(),
        Some(Arc::clone(&perm_registry)),
        perm_timeout,
        worktree_cfg.clone(),
        None,
        Some(Arc::clone(&liveness_board)),
    );

    // 5. Derive startup from the same parse; the watcher freezes even an absent policy.
    let source = FileConfigSource::served(
        config_path.clone(),
        budget_policy.as_ref().map(|p| p.digest()),
        raw.into_bytes(),
    );
    preflight_runtimes(&snapshot, None); // warn early if a sandbox runtime isn't responding at serve boot
                                         // Increment A before-first-use crash recovery: reap only DEAD
                                         // (same host + free lease) orphans of this instance's owners
                                         // (`:rw` ∪ `:ro`); a live concurrent run holds its lease and is
                                         // spared. serve is long-running with no END-sweep — per-backend
                                         // retire reaps with the runtime alive, and the next run's recovery
                                         // catches any crash leftover.
                                         // serve never runs [verify] (implement-only) — nothing to include here.
    recover_orphans(&snapshot, &config_path, &host, None);
    if let Some(wc) = &worktree_cfg {
        bridge_worktree::sweep::sweep_orphans_async(
            wc.root.clone(),
            host.clone(),
            &bridge_core::liveness::FsLeaseProbe,
        )
        .await;
    }
    // Fan-out source label (wire-observable in fan-out artifacts): the default
    // entry's `name` if set, else the default agent id, so a non-Kiro default
    // (e.g. codex) isn't mislabeled "kiro".
    let default_label = snapshot
        .entries
        .iter()
        .find(|e| e.id == snapshot.default)
        .and_then(|e| e.name.clone())
        .unwrap_or_else(|| snapshot.default.as_str().to_string());
    // advertise-models: capture (id, entry) pairs BEFORE the snapshot moves into `Registry::new`, so the
    // startup probe + SIGHUP re-probe can build the model catalog host-side (sandbox-independent; spec §2).
    let probe_entries: Vec<(String, AgentEntry)> = snapshot
        .entries
        .iter()
        .map(|e| (e.id.as_str().to_string(), e.clone()))
        .collect();
    // Registry::new VALIDATES the snapshot → boot fails loud on bad config (spec §7).
    // Warm-session expiry only drops a lease; idle retirement frees the shared adapter process
    // (and its agent-side session/MCP children) once no lease has used it for the TTL.
    let registry = Arc::new(
        Registry::new_bound_observed(snapshot, spawn)?
            .with_idle_ttl(Duration::from_secs(cfg.server.adapter_idle_ttl_secs)),
    );
    let billing = Arc::new(config::BillingProviderV1::from_registry(Arc::clone(
        &registry,
    )));

    // 6. Reconcile loop — consume `watch()` and `apply()` each new snapshot so
    //    on-disk edits hot-reload the live registry. The watch stream is held for
    //    the bridge's lifetime by the spawned task.
    {
        let reg = Arc::clone(&registry);
        let billing = Arc::clone(&billing);
        let mut watch = source.watch();
        let recover_config = config_path.clone();
        let recover_host = host.clone();
        tokio::spawn(async move {
            use futures::StreamExt;
            while let Some(snap) = watch.next().await {
                // Increment A: recover crash-orphans for any owners a hot-reload introduces, BEFORE
                // applying (idempotent; only DEAD same-host orphans are reaped, never a live run's).
                // B2: recover_orphans shells out to the container runtime (blocking, potentially seconds
                // against a wedged daemon) and runs on the LIVE serve runtime here — offload to the
                // blocking pool so it can't park a tokio worker. Awaited INLINE to preserve the
                // recover-before-apply ordering.
                let snap_c = snap.clone();
                let config_c = recover_config.clone();
                let host_c = recover_host.clone();
                run_blocking(move || recover_orphans(&snap_c, &config_c, &host_c, None)).await;
                match billing.apply(reg.as_ref(), snap).await {
                    Ok(()) => {
                        tracing::info!(
                            target: "a2a_bridge::config_reload",
                            "config reload applied"
                        );
                    }
                    Err(e) => {
                        tracing::error!(target: "a2a_bridge", error = ?e, "registry reconcile failed");
                    }
                }
            }
        });
    }

    // 7. Build the remaining port Arc<dyn Trait> wrappers.
    let auth = Arc::new(AlwaysGrant);
    let store = Arc::new(SqliteStore::open_in_memory()?);

    // 7a. Workflows (W1): load the [[workflows]] graphs (prompt files resolve
    //     relative to the config file's directory), build a WorkflowExecutor over
    //     the live registry, and wire both the route (skill->Workflow precedence)
    //     and the inbound server (the streaming workflow producer) with them.
    //     load_workflows fails loud (ConfigError) on a bad graph / missing prompt.
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let wf_map = cfg.load_workflows(base)?;
    let executor = Arc::new(bridge_workflow::executor::WorkflowExecutor::new(
        Arc::clone(&registry) as _,
    ));
    let route = Arc::new(SkillRoute::with_workflows(
        Arc::clone(&registry) as _,
        wf_map.keys().map(|k| k.as_str().to_string()).collect(),
    ));

    // Delegation port: real PeerDelegation when [delegation] is configured; StubDelegation otherwise.
    let delegation: Arc<dyn DelegationPort> = match &cfg.delegation {
        Some(d) => Arc::new(PeerDelegation::new(
            &d.peer_url,
            &d.auth,
            Duration::from_secs(d.timeout_secs),
        )),
        None => Arc::new(StubDelegation),
    };

    // W3b: the task and workflow-history authorities share one durable SQLite store.
    // An explicit [store] path wins; otherwise the owner-private platform path is selected once.
    // sweep_interrupted is REPLACED by resume_working_tasks:
    // the resume routine decides per-task whether to re-run or interrupt based on the
    // workflow snapshot + attempt cap, rather than unconditionally sweeping all Working rows.
    let resume_cap = cfg
        .store
        .as_ref()
        .and_then(|s| s.resume_attempt_cap)
        .unwrap_or(3);
    let (task_store, workflow_history) = open_serve_history_stores(&cfg, base)?;

    let metrics_cfg = cfg.metrics_config()?;
    let traces_cfg = cfg.traces_config()?;
    let prometheus_observer = if metrics_cfg.enabled && metrics_cfg.prometheus {
        let vocab = bridge_observ::LabelVocabulary {
            agents: probe_entries
                .iter()
                .map(|(agent, _)| agent.as_str().to_string())
                .collect(),
            models: probe_entries
                .iter()
                .filter_map(|(_, entry)| entry.model.clone())
                .collect(),
            efforts: probe_entries
                .iter()
                .filter_map(|(_, entry)| entry.effort.as_ref().map(effort_to_string))
                .collect(),
        };
        let workflow_vocab = bridge_observ::WorkflowLabelVocabulary {
            workflows: wf_map.keys().map(|id| id.as_str().to_string()).collect(),
            task_classes: ["workflow".to_string(), "direct".to_string()]
                .into_iter()
                .collect(),
            policies: ["r2f0a".to_string()].into_iter().collect(),
        };
        Some(Arc::new(
            bridge_observ::PrometheusObserver::new_with_workflow_vocabulary(vocab, workflow_vocab)?,
        ))
    } else {
        None
    };

    if let Some(prom) = &prometheus_observer {
        let rows = task_store.turn_log_rows().await.unwrap_or_else(|e| {
            tracing::warn!(target: "a2a_bridge", error = ?e, "turn_log rebuild skipped");
            Vec::new()
        });
        prom.rebuild_from_turn_log(&rows);
    }

    let dedupe = if metrics_cfg.enabled {
        prometheus_observer
            .as_ref()
            .map(|p| p.dedupe())
            .unwrap_or_else(|| Arc::new(bridge_observ::TurnDedupe::default()))
    } else {
        Arc::new(bridge_observ::TurnDedupe::default())
    };

    let install_turn_log = turn_log_observer_enabled(&metrics_cfg, &traces_cfg);
    let observer: Arc<dyn bridge_core::ports::Observer> =
        if !metrics_cfg.enabled && !install_turn_log {
            Arc::new(bridge_observ::NoopObserver)
        } else {
            let mut sinks: Vec<Arc<dyn bridge_core::ports::Observer>> = Vec::new();
            if let Some(prom) = &prometheus_observer {
                sinks.push(prom.clone());
            }
            if install_turn_log {
                let dropped = prometheus_observer
                    .as_ref()
                    .map(|p| p.drop_counter())
                    .unwrap_or_else(bridge_observ::DropCounter::disabled);
                sinks.push(Arc::new(bridge_observ::TurnLogObserver::new(
                    task_store.clone(),
                    dropped,
                    1024,
                    Arc::new(|| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64
                    }),
                )));
            }

            Arc::new(bridge_observ::DedupObserver::new_with_dedupe(
                Arc::new(bridge_observ::FanoutObserver::new(sinks)),
                dedupe,
            ))
        };

    // 7b. advertise-models: probe each agent's advertised model/effort/mode catalog HOST-SIDE before the
    //     first card is served (bounded + degrade-per-agent; spec §5). Agents whose probe failed are
    //     re-probed once after a short fixed delay, still before the listener binds. Held behind an
    //     `ArcSwap` the card reads lock-free; a `SIGHUP` handler (below) re-probes and atomically swaps
    //     it. The advertised list is account/adapter-driven and sandbox-independent, so this never spins
    //     a container.
    let probe_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"));
    let worktrees_enabled = worktree_cfg.as_ref().is_some_and(|runtime| runtime.enabled);
    let model_catalog = Arc::new(arc_swap::ArcSwap::from_pointee({
        let mut catalog = catalog_probe::probe_all_at_startup(&probe_entries, &probe_cwd).await;
        mask_fork_for_worktrees(&mut catalog, worktrees_enabled);
        catalog
    }));

    // Slice 0 warm sessions: share the live registry with the SessionManager and reap idle handles.
    // #10 slice 1: the SessionManager and the Coordinator (built below) share ONE clock.
    // SystemClock is behaviourally identical to `SessionManager::new`'s internal default,
    // but making it explicit lets both owners of turn-lifecycle state read one time source.
    let clock: Arc<dyn bridge_coordinator::clock::Clock> =
        Arc::new(bridge_coordinator::clock::SystemClock);
    let warm_ttl = cfg.server.warm_idle_ttl_secs;
    let registry_for_sessions: Arc<dyn AgentRegistry> = registry.clone();
    let session_manager = Arc::new(
        bridge_a2a_inbound::session_manager::SessionManager::new_with_clock(
            registry_for_sessions,
            Duration::from_secs(warm_ttl),
            clock.clone(),
        )
        .with_permission_registry(Arc::clone(&perm_registry))
        .with_warn_fraction(cfg.server.warm_usage_warn_fraction)
        .with_compact_summarize_timeout(Duration::from_secs(
            cfg.server.compact_summarize_timeout_secs.unwrap_or(120),
        )),
    );

    // 8. Build the ONE Coordinator (#10 slice 1), then construct the inbound server
    //    ADOPTING its shared turn-lifecycle STATE. The Coordinator owns the state;
    //    A2A becomes a co-equal adapter over the SAME instances (no parallel copies).
    //    D1: the ONE in-memory `store` is instance-shared as the Coordinator's
    //    session_store (NOT a second store, NOT file-backed). B3: ONE BatchRuntime.
    let base_url = format!("http://{}", cfg.server.addr);
    let session_store: Arc<dyn bridge_core::ports::SessionStore> = store;
    let batch = batch_runtime(&cfg, Arc::clone(&observer))?;
    // #10 slice 1: the Coordinator's `allowed_cwd_root` is INERT until a handler
    // delegates a cwd-gated op (batch/detached submit — a later slice). Passing
    // `None` now keeps boot behavior-preserving: the A2A wire cwd-gate still runs
    // off the adapter's `Option<String>` root (`with_allowed_cwd_root` below), and
    // parsing the config string here would add a new boot-time failure mode
    // (`SessionCwd::parse` rejects empty/relative roots) that serve never had. The
    // real parsed root is wired at the slice that consumes it.
    let workflow_history_for_metrics = workflow_history.clone();
    let workflow_admission = build_workflow_admission(
        &cfg,
        Arc::clone(&registry) as Arc<dyn AgentRegistry>,
        &config_path,
        worktree_cfg.as_ref(),
        &[],
        &[],
    )?;
    let coordinator = build_coordinator(
        &cfg,
        budget_policy.clone(),
        billing,
        session_manager,
        executor,
        wf_map,
        task_store,
        Arc::clone(&session_store),
        Arc::clone(&policy),
        Arc::clone(&registry) as Arc<dyn AgentRegistry>,
        clock,
        None,
        batch,
        Arc::clone(&observer),
        resume_cap,
        traces_cfg.enabled,
        traces_cfg.max_task_turns,
        workflow_history,
        workflow_admission,
        Arc::clone(&perm_registry),
        warm_ttl,
    )?;
    // The inbound server is a thin adapter over the ONE Coordinator (#10 slice 7):
    // the Coordinator owns the registry/policy/stores/session-manager/workflow maps/
    // batch; the adapter keeps only wire state (route/auth/base_url/delegation/label/
    // model_catalog + the Option<String> cwd-gate root). Boot resume runs via
    // `coordinator.resume()` below (slice 4) — exactly ONE resume path, over the SAME
    // shared store the detached submits write to.
    let admin_token = match cfg.server.admin_token_env.as_deref() {
        Some(env_name) => {
            let token = std::env::var(env_name).map_err(|_| {
                format!(
                    "serve: [server].admin_token_env={env_name:?} is configured but not set in environment"
                )
            })?;
            if token.is_empty() {
                return Err(format!(
                    "serve: [server].admin_token_env={env_name:?} is set but empty"
                )
                .into());
            }
            Some(token)
        }
        None => None,
    };
    let server = Arc::new(
        InboundServer::from_coordinator(
            Arc::clone(&coordinator),
            route,
            auth,
            base_url,
            delegation,
            default_label.clone(),
        )
        .with_allowed_cwd_root(cfg.allowed_cwd_root.clone())
        .with_model_catalog(Arc::clone(&model_catalog))
        .with_liveness_board(liveness_board)
        .with_trace_http_config(bridge_a2a_inbound::server::TraceHttpConfig {
            enabled: traces_cfg.enabled,
            journal_max_bytes: traces_cfg.journal_max_bytes,
            journal_max_events: traces_cfg.journal_max_events,
            artifact_max_bytes: traces_cfg.artifact_max_bytes,
            max_task_turns: traces_cfg.max_task_turns,
        })
        .with_metrics_endpoint(prometheus_observer.as_ref().map(|p| p.endpoint()))
        .with_admin_token(admin_token),
    );

    // 8a. SIGHUP → re-probe the model catalog and atomically swap it (no background timer; owner decision).
    //     The card path reads the new catalog on its next request; in-flight requests are never dropped.
    {
        let sighup_catalog = Arc::clone(&model_catalog);
        let sighup_entries = probe_entries.clone();
        let sighup_cwd = probe_cwd.clone();
        tokio::spawn(async move {
            let mut hup = match tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::hangup(),
            ) {
                Ok(sig) => sig,
                Err(e) => {
                    tracing::warn!(target: "a2a_bridge", error = %e, "SIGHUP handler unavailable; model catalog will not hot-refresh");
                    return;
                }
            };
            while hup.recv().await.is_some() {
                tracing::info!(target: "a2a_bridge", "SIGHUP: re-probing model catalog");
                let mut fresh = catalog_probe::probe_all(&sighup_entries, &sighup_cwd).await;
                mask_fork_for_worktrees(&mut fresh, worktrees_enabled);
                sighup_catalog.store(Arc::new(fresh));
            }
        });
    }

    // 8b. Resume in-flight detached workflows from their checkpoints BEFORE accepting
    //     new requests. Boot order: open store → build server → resume → bind listener.
    //     Both configured and owner-private stores may contain work requiring reconciliation.
    //     #10 slice 4: resume via the Coordinator (its resume() dispatches to the SAME
    //     batch::resume_all / detached::resume_non_batch_tasks over the SHARED store +
    //     BatchRuntime as the adapter's resume_working_tasks). This REPLACES the adapter
    //     call — NEVER both, or a working task double-spawns two runners (Fable M4).
    if budget_policy.is_some() {
        eprintln!("a2a-bridge: recovery disabled under caps; outstanding records preserved");
    } else {
        coordinator.resume().await?;
    }
    if let Some(prometheus) = &prometheus_observer {
        match &workflow_history_for_metrics {
            Ok(history) => match history.completed_between(0, i64::MAX).await {
                Ok(rows) => prometheus.rebuild_from_workflow_history(&rows),
                Err(error) => {
                    observer.record_workflow(
                        &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable {
                            reason: error.reason,
                        },
                    );
                    tracing::warn!(target: "a2a_bridge",
                        reason = error.reason.as_str(),
                        "workflow metric history rebuild skipped"
                    );
                }
            },
            Err(reason) => {
                observer.record_workflow(
                    &bridge_core::ports::WorkflowObsEvent::TelemetryUnavailable { reason: *reason },
                );
                tracing::warn!(target: "a2a_bridge",
                    reason = reason.as_str(),
                    "workflow metric history rebuild skipped"
                );
            }
        }
    }

    // 8c. Build the axum router (keep a clone of `server` for signal-initiated drain).
    let signal_server = Arc::clone(&server);
    let drain_shutdown = server.drain_shutdown_token();
    let force_shutdown = tokio_util::sync::CancellationToken::new();
    spawn_serve_signal_drain(signal_server, force_shutdown.clone());
    let router = server.router();

    // 9. Bind and serve. First SIGINT/SIGTERM initiates graceful admission drain (503 for new
    //    work, lets in-flight work finish, then triggers `drain_shutdown`). A second signal or
    //    bounded shutdown grace forces exit so a stalled SSE client cannot hang shutdown forever.
    let listener = tokio::net::TcpListener::bind(&cfg.server.addr).await?;
    tracing::info!(target: "a2a_bridge", addr = %cfg.server.addr, agent = %default_label, "a2a-bridge listening");
    let http_shutdown_token = drain_shutdown.clone();
    let http_force_token = force_shutdown.clone();
    let serve_fut = std::future::IntoFuture::into_future(
        axum::serve(listener, router).with_graceful_shutdown(async move {
            tokio::select! {
                _ = http_shutdown_token.cancelled() => {
                    tracing::info!(target: "a2a_bridge", "graceful drain complete; stopping HTTP listener");
                }
                _ = http_force_token.cancelled() => {
                    tracing::warn!(target: "a2a_bridge", "forced shutdown triggered; stopping HTTP listener");
                }
            }
        }),
    );
    let mut forced_exit = false;
    tokio::pin!(serve_fut);
    tokio::select! {
        res = &mut serve_fut => {
            res?;
        }
        _ = async {
            tokio::select! {
                _ = drain_shutdown.cancelled() => {
                    // Once drained, cap open-connection shutdown so a stalled SSE reader cannot
                    // hold the process open indefinitely.
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                        _ = force_shutdown.cancelled() => {}
                    }
                }
                _ = force_shutdown.cancelled() => {}
            }
        } => {
            forced_exit = true;
            tracing::warn!(target: "a2a_bridge", "HTTP graceful shutdown deadline exceeded or second signal received; forcing exit");
        }
    }

    // On an explicit forced shutdown (second signal or HTTP grace expiry), return immediately
    // without blocking on warm-session teardown. On a normal drain exit, race bounded release_all()
    // against a late second signal so shutdown remains interruptible through every phase.
    if forced_exit || force_shutdown.is_cancelled() {
        return Err("serve exited via forced shutdown before all connections drained".into());
    }
    tokio::select! {
        res = tokio::time::timeout(
            Duration::from_secs(15),
            coordinator.session_manager.release_all(),
        ) => {
            if res.is_err() {
                tracing::warn!(target: "a2a_bridge", "timed out releasing warm sessions during serve shutdown");
            }
        }
        _ = force_shutdown.cancelled() => {
            tracing::warn!(target: "a2a_bridge", "second shutdown signal received during warm-session release; forcing exit");
            return Err("serve exited via forced shutdown during warm-session release".into());
        }
    }
    tracing::info!(target: "a2a_bridge", "a2a-bridge shut down cleanly");

    Ok(())
}

#[cfg(unix)]
pub(crate) async fn wait_shutdown_signal(
    sigterm: &mut Option<tokio::signal::unix::Signal>,
) -> &'static str {
    let term = async {
        match sigterm.as_mut() {
            Some(sig) => {
                let _ = sig.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        _ = term => "SIGTERM",
    }
}

#[cfg(not(unix))]
pub(crate) async fn wait_shutdown_signal(_sigterm: &mut Option<()>) -> &'static str {
    let _ = tokio::signal::ctrl_c().await;
    "SIGINT"
}

pub(crate) fn spawn_serve_signal_drain(
    server: Arc<InboundServer>,
    force_shutdown: tokio_util::sync::CancellationToken,
) {
    tokio::spawn(async move {
        #[cfg(unix)]
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        #[cfg(not(unix))]
        let mut sigterm: Option<()> = None;

        let first = wait_shutdown_signal(&mut sigterm).await;
        tracing::info!(target: "a2a_bridge",
            signal = first,
            "received shutdown signal; starting graceful admission drain (send a second signal to force exit)"
        );
        server.start_drain(true);

        let shutdown_tok = server.drain_shutdown_token();
        let deadline = tokio::time::sleep(Duration::from_secs(30));
        tokio::pin!(deadline);

        // Phase 1: wait for drain completion, a second signal, or the 30s signal-drain grace.
        let mut drain_completed = false;
        tokio::select! {
            _ = shutdown_tok.cancelled() => {
                drain_completed = true;
            }
            sig = wait_shutdown_signal(&mut sigterm) => {
                tracing::warn!(target: "a2a_bridge",
                    signal = sig,
                    "received second shutdown signal; forcing immediate exit"
                );
                force_shutdown.cancel();
            }
            _ = &mut deadline => {
                tracing::warn!(target: "a2a_bridge", "signal drain grace (30s) expired; forcing shutdown");
                force_shutdown.cancel();
            }
        }

        // Phase 2: if drain completed normally, keep listening for a second signal throughout
        // HTTP connection teardown and warm-session release.
        if drain_completed {
            let sig = wait_shutdown_signal(&mut sigterm).await;
            tracing::warn!(target: "a2a_bridge",
                signal = sig,
                "received second shutdown signal during teardown; forcing immediate exit"
            );
            force_shutdown.cancel();
        }
    });
}
