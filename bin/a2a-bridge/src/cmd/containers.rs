use crate::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OperatorContainerAuthorityV1 {
    pub(crate) runtime: String,
    pub(crate) identity: bridge_core::reaper::ContainerRuntimeIdentityV1,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OperatorIdentityObservationV1 {
    Found(bridge_core::reaper::ContainerRuntimeIdentityV1),
    Absent,
    Unknown,
}

pub(crate) fn operator_observe_container_identity(
    runtime: &str,
    selector: &str,
) -> OperatorIdentityObservationV1 {
    let inspected = bridge_core::control_command::output_with_policy(
        std::process::Command::new(runtime).args([
            "container",
            "inspect",
            "--format",
            bridge_core::reaper::CONTAINER_IDENTITY_FORMAT,
            selector,
        ]),
        bridge_core::control_command::OutputPolicy::STDOUT,
    );
    match inspected {
        Ok(output) if output.status.success() => {
            return bridge_core::reaper::parse_container_identity(&output.stdout)
                .map(OperatorIdentityObservationV1::Found)
                .unwrap_or(OperatorIdentityObservationV1::Unknown);
        }
        Ok(_) => {}
        Err(_) => return OperatorIdentityObservationV1::Unknown,
    }

    let inventory = bridge_core::control_command::output_with_policy(
        std::process::Command::new(runtime).args([
            "container",
            "ps",
            "--all",
            "--no-trunc",
            "--format",
            bridge_core::reaper::CONTAINER_INVENTORY_FORMAT,
        ]),
        bridge_core::control_command::OutputPolicy::STDOUT,
    );
    match inventory {
        Ok(output) if output.status.success() => {
            match bridge_core::reaper::parse_container_inventory_contains(&output.stdout, selector)
            {
                Ok(false) => OperatorIdentityObservationV1::Absent,
                Ok(true) | Err(_) => OperatorIdentityObservationV1::Unknown,
            }
        }
        Ok(_) | Err(_) => OperatorIdentityObservationV1::Unknown,
    }
}

pub(crate) fn select_operator_container_authority(
    observations: Vec<(String, OperatorIdentityObservationV1)>,
) -> Option<OperatorContainerAuthorityV1> {
    let mut selected = None;
    for (runtime, observation) in observations {
        match observation {
            OperatorIdentityObservationV1::Found(identity) if selected.is_none() => {
                selected = Some(OperatorContainerAuthorityV1 { runtime, identity });
            }
            OperatorIdentityObservationV1::Found(_) | OperatorIdentityObservationV1::Unknown => {
                return None;
            }
            OperatorIdentityObservationV1::Absent => {}
        }
    }
    selected
}

pub(crate) fn operator_identity_matches(
    authority: &OperatorContainerAuthorityV1,
    current: &bridge_core::reaper::ContainerRuntimeIdentityV1,
) -> bool {
    current == &authority.identity
}

pub(crate) fn discover_operator_container_authority(
    runtimes: &[String],
    selector: &str,
) -> Option<OperatorContainerAuthorityV1> {
    select_operator_container_authority(
        runtimes
            .iter()
            .map(|runtime| {
                (
                    runtime.clone(),
                    operator_observe_container_identity(runtime, selector),
                )
            })
            .collect(),
    )
}

pub(crate) fn operator_remove_container(authority: &OperatorContainerAuthorityV1) -> bool {
    let current = operator_observe_container_identity(
        &authority.runtime,
        &authority.identity.immutable_container_id,
    );
    let OperatorIdentityObservationV1::Found(current) = current else {
        return false;
    };
    if !operator_identity_matches(authority, &current) {
        return false;
    }
    bridge_core::control_command::output_with_policy(
        std::process::Command::new(&authority.runtime).args([
            "rm",
            "-f",
            &authority.identity.immutable_container_id,
        ]),
        bridge_core::control_command::OutputPolicy::STDOUT,
    )
    .is_ok_and(|output| output.status.success())
}

/// Execute `a2a-bridge containers <list|reap>` — the operator view/cleanup over Increment A's managed
/// containers. Reads the docker labels + probes the per-run `flock` lease to classify each container
/// (Alive/Dead/Unknown), scoped (by default) to the owners THIS `--config` would spawn. Pure cores live in
/// the `containers` module; this orchestrates the config load + docker shell-out + lease probe. Synchronous
/// (no async I/O — just `std::process` + filesystem lease probes).
pub(crate) fn containers_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", containers::CONTAINERS_USAGE);
        return Ok(());
    }
    // Subcommand: list (default) | reap (a leading non-flag token).
    let has_sub = args.first().map(|a| !a.starts_with("--")).unwrap_or(false);
    let sub = if has_sub { args[0].as_str() } else { "list" };

    let mut config: Option<PathBuf> = None;
    let mut all = false;
    let mut older_than: Option<String> = None;
    let mut flags = containers::ReapFlags::default();
    let mut it = args.iter();
    if has_sub {
        it.next(); // consume the subcommand positional
    }
    while let Some(f) = it.next() {
        match f.as_str() {
            "--config" => {
                config = Some(PathBuf::from(
                    it.next().ok_or("containers: --config needs a value")?,
                ))
            }
            "--all" => all = true,
            "--all-dead" => flags.all_dead = true,
            "--stale" => flags.stale = true,
            "--older-than" => {
                older_than = Some(
                    it.next()
                        .ok_or("containers: --older-than needs a value")?
                        .clone(),
                )
            }
            "--run" => {
                flags.run = Some(it.next().ok_or("containers: --run needs a value")?.clone())
            }
            "--owner" => {
                flags.owner = Some(
                    it.next()
                        .ok_or("containers: --owner needs a value")?
                        .clone(),
                )
            }
            "--force" => {
                flags.force = Some(
                    it.next()
                        .ok_or("containers: --force needs a value")?
                        .clone(),
                )
            }
            other => {
                return Err(format!(
                    "containers: unknown flag {other:?}\n{}",
                    containers::CONTAINERS_USAGE
                )
                .into());
            }
        }
    }
    let window = older_than.as_deref().unwrap_or("1h");
    let config_path = config.unwrap_or_else(|| PathBuf::from(CONFIG_PATH));

    // Derive THIS config's owners + runtimes (the default scope), exactly as the spawn factory does.
    let raw = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("containers: read config {config_path:?}: {e}"))?;
    let cfg = config::RegistryConfig::parse(&raw)
        .map_err(|e| format!("containers: config parse: {e}"))?;
    // F-1 item 1: capture [verify]'s runtime (best-effort default, same as compose_sandbox's) BEFORE
    // `into_snapshot` moves `cfg` — so a verify-only runtime (e.g. podman when every agent is docker)
    // is still scanned/reaped by `containers list|reap`.
    let verify_runtime = cfg.verify.as_ref().map(|v| {
        v.runtime
            .clone()
            .unwrap_or_else(|| bridge_core::domain::DEFAULT_RUNTIME.to_string())
    });
    let snapshot = cfg
        .into_snapshot()
        .map_err(|e| format!("containers: snapshot: {e}"))?;
    let owner_config_path =
        std::fs::canonicalize(&config_path).unwrap_or_else(|_| config_path.clone());
    let mut my_owners: Vec<String> = rw_sweep_targets(&snapshot, &owner_config_path)
        .into_iter()
        .chain(ro_sweep_targets(&snapshot, &owner_config_path))
        .map(|(_runtime, owner)| owner)
        .collect();
    my_owners.sort();
    my_owners.dedup();
    let runtimes = {
        let r = run_guard_runtimes(&snapshot, &owner_config_path, verify_runtime.as_deref());
        if r.is_empty() {
            vec!["docker".to_string()]
        } else {
            r
        }
    };
    let my_host = bridge_core::liveness::host_id();
    let probe = bridge_core::liveness::FsLeaseProbe;

    // Read + classify every managed container across this config's runtimes (a record's host+lease drive
    // the liveness verdict; `is_stale` is only meaningful — and only probed — for Alive ones).
    let mut classified: Vec<containers::ClassifiedRecord> = Vec::new();
    let mut managed_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for runtime in &runtimes {
        let Ok(out) =
            bridge_core::control_command::output(std::process::Command::new(runtime).args([
                "ps",
                "-a",
                "--filter",
                "label=a2a.managed=1",
                "--format",
                containers::LIST_FORMAT,
            ]))
        else {
            eprintln!("containers: runtime {runtime} unavailable");
            continue;
        };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some(rec) = containers::parse_record(line) else {
                continue;
            };
            managed_names.insert(rec.name.clone());
            let labels = std::collections::HashMap::from([
                ("a2a.host".to_string(), rec.host.clone()),
                ("a2a.lease".to_string(), rec.lease.clone()),
            ]);
            let verdict = bridge_core::run_identity::classify(&labels, &my_host, &probe);
            let stale = verdict == bridge_core::run_identity::Verdict::Alive
                && bridge_core::reaper::is_stale(runtime, &rec.name, window);
            classified.push(containers::ClassifiedRecord {
                rec,
                verdict,
                stale,
            });
        }
    }

    match sub {
        "list" => {
            let now = epoch_secs().parse::<u64>().unwrap_or(0);
            println!("{}", containers::LIST_HEADER);
            let mut shown = 0;
            for c in &classified {
                if containers::list_visible(&c.rec, all, &my_owners) {
                    println!("{}", containers::format_row(c, now));
                    shown += 1;
                }
            }
            if shown == 0 {
                println!(
                    "(no managed containers{})",
                    if all {
                        ""
                    } else {
                        " for this config — pass --all to show every owner"
                    }
                );
            }
            // Legacy pass: pre-Increment-A unlabeled `a2a-(ro|rw)-*` names (no `a2a.managed`), list-only.
            let mut legacy: Vec<String> = Vec::new();
            for runtime in &runtimes {
                if let Ok(out) = bridge_core::control_command::output(
                    std::process::Command::new(runtime).args([
                        "ps",
                        "-a",
                        "--format",
                        "{{.Names}}",
                    ]),
                ) {
                    for name in String::from_utf8_lossy(&out.stdout).lines() {
                        let name = name.trim();
                        if containers::is_legacy_name(name) && !managed_names.contains(name) {
                            legacy.push(name.to_string());
                        }
                    }
                } else {
                    eprintln!("containers: runtime {runtime} unavailable during legacy listing");
                }
            }
            legacy.sort();
            legacy.dedup();
            for name in legacy {
                println!(
                    "{name:<28} -    legacy   -          -        -      -     (reap with --force {name})"
                );
            }
            Ok(())
        }
        "reap" => {
            let plan = containers::reap_plan(&classified, &flags, &my_owners);
            if plan.is_empty() {
                println!("containers reap: nothing to reap");
                return Ok(());
            }
            for selector in &plan {
                let removed = discover_operator_container_authority(&runtimes, selector)
                    .as_ref()
                    .is_some_and(operator_remove_container);
                if removed {
                    println!("reaped {selector}");
                } else {
                    println!("skipped (unresolved) {selector}");
                }
            }
            Ok(())
        }
        other => Err(format!(
            "containers: unknown action {other:?} (expected: list | reap)\n{}",
            containers::CONTAINERS_USAGE
        )
        .into()),
    }
}
