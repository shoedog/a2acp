use crate::*;

// ---------------------------------------------------------------------------
// `implement` subcommand (Slice B2b-1)
// ---------------------------------------------------------------------------

pub(crate) enum ImplementMode {
    Fresh {
        input: String,
        repo: PathBuf,
        base_ref: Option<String>,
        workflow: String,
    },
    Resume {
        resume_id: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LangArg {
    Auto,
    Explicit(String),
    None,
}

pub(crate) struct ImplementArgs {
    pub(crate) mode: ImplementMode,
    pub(crate) config: PathBuf,
    /// `--merge`: after the run, land an Approved result into source_repo (ADR-0027). Approved-only sugar.
    pub(crate) merge: bool,
    /// `--onto <branch>`: the merge target (when `--merge`); else `[merge].target_ref` / `base_ref`.
    pub(crate) onto: Option<String>,
    /// `--depth auto|light|standard|thorough`: None means use `[review].default_depth`.
    pub(crate) depth: Option<review::Depth>,
    /// `--lang auto|none|<id>`: language profile selection for warm+verify.
    pub(crate) lang: LangArg,
    /// `--strict-brief`: abort before clone/spawn when lint reports VIOLATION.
    pub(crate) strict_brief: bool,
}

pub(crate) const IMPLEMENT_USAGE: &str = "\
usage: a2a-bridge implement --input <file|-> --repo <path> [--config <path>] [--base-ref <ref>] [--workflow <id>] [--depth auto|light|standard|thorough] [--strict-brief] [--merge [--onto <branch>]]
       a2a-bridge implement --resume <id> [--config <path>] [--merge [--onto <branch>]]
  --input <file|-> task-spec markdown to implement; use '-' to read stdin (required)
  --repo <path>   the repo to implement in; cloned into a quarantine under allowed_cwd_root (required)
  --config <path> registry config defining the impl agent + [implement]/[verify]/[review] (default: ./a2a-bridge.toml)
  --base-ref      branch/SHA to start from (default: the repo HEAD)
  --workflow <id> the edit workflow (default: implement-edit)
  --depth         review depth: auto|light|standard|thorough (default: [review].default_depth, else auto)
  --lang          language profile: auto|none|<id> (default: auto; auto detects from repo markers)
  --strict-brief abort before cloning/spawning when brief lint reports a VIOLATION
  --merge         after an Approved run, land it via `merge` (sugar for `a2a-bridge merge <id>`)
  --onto <branch> merge target when --merge is set (else [merge].target_ref, else the run's base_ref)
  --resume <id>   resume a stranded run by its <id> (the clone dir name)
Clones --repo, runs the warm containerized impl agent (edit+fix turns share one container+session),
verifies, reviews the diff, and hands off a branch to merge.";

pub(crate) fn parse_implement_args(args: &[String]) -> Result<ImplementArgs, BoxError> {
    if args.first().map(String::as_str) == Some("--resume") {
        let resume_id = args
            .get(1)
            .cloned()
            .ok_or("implement: --resume needs an <id>")?;
        let mut config = None;
        let mut merge = false;
        let mut onto = None;
        let mut depth = None;
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "--config" => {
                    config = Some(PathBuf::from(
                        args.get(i + 1).ok_or("implement: --config needs a value")?,
                    ));
                    i += 2;
                }
                "--merge" => {
                    merge = true;
                    i += 1;
                }
                "--onto" => {
                    onto = Some(
                        args.get(i + 1)
                            .ok_or("implement: --onto needs a value")?
                            .clone(),
                    );
                    i += 2;
                }
                "--depth" => {
                    let val = args.get(i + 1).ok_or("implement: --depth needs a value")?;
                    depth = Some(review::Depth::parse_flag(val.as_str())?);
                    i += 2;
                }
                other => {
                    return Err(format!(
                        "implement --resume: unexpected arg {other:?}\n{IMPLEMENT_USAGE}"
                    )
                    .into());
                }
            }
        }
        return Ok(ImplementArgs {
            mode: ImplementMode::Resume { resume_id },
            config: config.unwrap_or_else(|| PathBuf::from(CONFIG_PATH)),
            merge,
            onto,
            depth,
            lang: LangArg::Auto,
            strict_brief: false,
        });
    }

    let (mut input, mut repo, mut base_ref, mut config, mut workflow) =
        (None, None, None, None, None);
    let mut merge = false;
    let mut onto = None;
    let mut depth: Option<review::Depth> = None;
    let mut lang = LangArg::Auto;
    let mut strict_brief = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--merge" => {
                merge = true;
                i += 1;
            }
            "--strict-brief" => {
                strict_brief = true;
                i += 1;
            }
            "--onto" => {
                onto = Some(
                    args.get(i + 1)
                        .ok_or("implement: --onto needs a value")?
                        .clone(),
                );
                i += 2;
            }
            "--input" => {
                input = Some(
                    args.get(i + 1)
                        .ok_or("implement: --input needs a value")?
                        .clone(),
                );
                i += 2;
            }
            "--repo" => {
                repo = Some(PathBuf::from(
                    args.get(i + 1).ok_or("implement: --repo needs a value")?,
                ));
                i += 2;
            }
            "--base-ref" => {
                base_ref = Some(
                    args.get(i + 1)
                        .ok_or("implement: --base-ref needs a value")?
                        .clone(),
                );
                i += 2;
            }
            "--config" => {
                config = Some(PathBuf::from(
                    args.get(i + 1).ok_or("implement: --config needs a value")?,
                ));
                i += 2;
            }
            "--workflow" => {
                workflow = Some(
                    args.get(i + 1)
                        .ok_or("implement: --workflow needs a value")?
                        .clone(),
                );
                i += 2;
            }
            "--depth" => {
                let val = args.get(i + 1).ok_or("implement: --depth needs a value")?;
                depth = Some(review::Depth::parse_flag(val.as_str())?);
                i += 2;
            }
            "--lang" => {
                let val = args.get(i + 1).ok_or("implement: --lang needs a value")?;
                lang = match val.as_str() {
                    "auto" => LangArg::Auto,
                    "none" => LangArg::None,
                    s => LangArg::Explicit(s.to_string()),
                };
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(format!("implement: unknown flag {other:?}\n{IMPLEMENT_USAGE}").into());
            }
            other => {
                return Err(format!(
                    "implement: unexpected positional arg {other:?}\n{IMPLEMENT_USAGE}"
                )
                .into());
            }
        }
    }
    Ok(ImplementArgs {
        mode: ImplementMode::Fresh {
            input: input.ok_or_else(|| {
                format!("implement: --input <file|-> is required\n{IMPLEMENT_USAGE}")
            })?,
            repo: repo.ok_or_else(|| {
                format!("implement: --repo <path> is required\n{IMPLEMENT_USAGE}")
            })?,
            base_ref,
            workflow: workflow.unwrap_or_else(|| "implement-edit".into()),
        },
        config: config.unwrap_or_else(|| PathBuf::from(CONFIG_PATH)),
        merge,
        onto,
        depth,
        lang,
        strict_brief,
    })
}

/// B2b-3a: drain a review workflow stream → (completed, synth_output, reviewers_failed). Collects events +
/// delegates event reduction to `review::reduce`, retaining composite failures through the drain.
/// Keeps polling to the end so the executor runs its
/// cancel cleanup (backend.cancel/forget_session) even after a timeout cancel.
pub(crate) async fn drain_review(
    mut stream: bridge_workflow::executor::WorkflowAccountingStreamV1,
    telemetry: &ImplementAttemptTelemetry,
) -> (bool, String, usize) {
    use futures::StreamExt;
    let mut events = Vec::new();
    let mut failed = false;
    while let Some(item) = stream.next().await {
        match item {
            Ok(ev) => events.push(ev),
            Err(failure) => {
                failed = true;
                telemetry.record_accounting_failure(failure);
            }
        }
    }
    let (completed, output, reviewers_failed) = review::reduce(&events);
    (completed && !failed, output, reviewers_failed)
}

/// Resolve the single ContainerRw agent that drives BOTH the edit and fix turns of one warm session, or a
/// fail-loud reason. Edit & fix workflows must each be single-node and name the SAME ContainerRw agent (one
/// warm container/session can't serve two agents). Pure + Docker-free (validated pre-first-commit).
pub(crate) fn resolve_impl_identity(
    edit_graph: &bridge_workflow::graph::WorkflowGraph,
    fix_graph: Option<&bridge_workflow::graph::WorkflowGraph>,
    snapshot: &bridge_core::domain::RegistrySnapshot,
) -> Result<bridge_core::domain::AgentEntry, String> {
    let edit_node = match edit_graph.nodes.as_slice() {
        [n] => n,
        _ => return Err("edit workflow must be single-node for the warm session".into()),
    };
    let id = &edit_node.agent;
    if let Some(fg) = fix_graph {
        match fg.nodes.as_slice() {
            [n] if &n.agent == id => {}
            [_] => {
                return Err(
                    "fix workflow agent must match the edit agent (one warm session)".into(),
                );
            }
            _ => return Err("fix workflow must be single-node".into()),
        }
    }
    let entry = snapshot
        .entries
        .iter()
        .find(|e| &e.id == id)
        .ok_or_else(|| format!("impl agent {} not found in snapshot", id.as_str()))?
        .clone();
    if entry.kind != bridge_core::domain::AgentKind::ContainerRw {
        return Err(format!(
            "warm session requires a container_rw impl agent, got {:?}",
            entry.kind
        ));
    }
    Ok(entry)
}

pub(crate) fn select_profile(
    cfg: &config::RegistryConfig,
    lang: &LangArg,
    repo: &std::path::Path,
) -> Result<Option<bridge_core::profile::LanguageProfile>, config::ConfigError> {
    let profiles = cfg.language_profiles()?;
    let by_id = |id: &str| profiles.iter().find(|p| p.id == id).cloned();
    match lang {
        LangArg::None => Ok(None),
        LangArg::Explicit(id) => by_id(id).map(Some).ok_or_else(|| {
            let ids: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();
            config::ConfigError::Registry(format!(
                "--lang {id:?}: no [[languages]] profile with that id; configured: {ids:?}"
            ))
        }),
        LangArg::Auto => match lsp_mcp::lang::detect(repo) {
            lsp_mcp::lang::Detection::Detected(l) => by_id(l.as_str()).map(Some).ok_or_else(|| {
                config::ConfigError::Registry(format!(
                    "detected {} but no [[languages]] id={:?} profile; add one or pass --lang none",
                    l.as_str(),
                    l.as_str()
                ))
            }),
            lsp_mcp::lang::Detection::None => Err(config::ConfigError::Registry(format!(
                "could not detect a language at {repo:?}; pass --lang <id|none> (configured: {:?})",
                profiles.iter().map(|p| p.id.as_str()).collect::<Vec<_>>()
            ))),
            lsp_mcp::lang::Detection::Ambiguous => Err(config::ConfigError::Registry(format!(
                "ambiguous repo root at {repo:?} (multiple language markers); pass --lang <id|none> (configured: {:?})",
                profiles.iter().map(|p| p.id.as_str()).collect::<Vec<_>>()
            ))),
        },
    }
}

/// Convert the persisted `resolved_lang` from a checkpoint back to a `LangArg` for `select_profile`.
/// `None` (pre-4b checkpoint) -> re-detect for backward compat; `Some("none")` -> bare run; `Some(id)` -> explicit.
pub(crate) fn resume_lang_arg(resolved_lang: &Option<String>) -> LangArg {
    match resolved_lang.as_deref() {
        None => LangArg::Auto,
        Some("none") => LangArg::None,
        Some(id) => LangArg::Explicit(id.to_string()),
    }
}

/// Capture command diagnostics together, but keep cache helper protocols on stdout only.
pub(crate) fn docker_runner(program: &str, argv: &[String]) -> std::io::Result<(i32, String)> {
    let out = std::process::Command::new(program).args(argv).output()?;
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let protocol = argv.iter().any(|arg| arg == verify::CACHE_MAINTENANCE)
        || argv
            .first()
            .is_some_and(|arg| arg == "ps" || arg == "volume");
    if protocol {
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
    } else {
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    Ok((out.status.code().unwrap_or(-1), combined))
}

/// Run the B2b-2 verify once (total). `verify_cfg` was captured pre-snapshot. The verdict run itself never
/// fails (a runner error becomes a failed result); a config error reduces to `ConfigError`.
/// Returns `Skipped` immediately when `profile` is `None` (`--lang none`).
///
/// `run`/`owner` (F-1 item 1) name + label every verify container so the ADR-0021 label reaper,
/// `containers list|reap`, and — via `owner`, which `verify_sweep_target` computes from the STABLE source
/// repo, never the per-run clone — the NEXT process's `recover_orphans` can all find it.
/// `recover_orphans`, not the caller's `RunEndGuard`, is the SIGKILL-covering path: `RunEndGuard` is a
/// `Drop` guard that runs on clean exit or a panic unwind only.
#[allow(clippy::too_many_arguments)] // 2 more than before F-1 item 1: the naming/labeling identity
pub(crate) fn run_verify_step(
    verify_cfg: &Option<Result<verify::VerifyConfig, config::ConfigError>>,
    profile: Option<&bridge_core::profile::LanguageProfile>,
    clone_cwd: &bridge_core::SessionCwd,
    repo: &std::path::Path,
    activity: &dyn bridge_core::attempt_activity::AttemptRecorder,
    run: &bridge_core::run_identity::RunHandle,
    owner: &str,
) -> verify::VerifyOutcome {
    let profile = match profile {
        None => {
            return verify::VerifyOutcome::Skipped {
                reason: "--lang none".into(),
            };
        }
        Some(p) => p,
    };
    match verify_cfg {
        None => verify::VerifyOutcome::NotConfigured,
        Some(Err(e)) => {
            eprintln!("[implement] verify: config error: {e:?} — skipping verify");
            verify::VerifyOutcome::ConfigError
        }
        Some(Ok(vcfg)) => {
            let repo_canon = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
            let cache_vol = verify::cache_volume_name(&vcfg.cache, &repo_canon.to_string_lossy());
            let image = profile.image.as_deref().unwrap_or(&vcfg.image);
            eprintln!(
                "[implement] verify: running {} command(s) in {}",
                profile.verify_commands.len(),
                image
            );
            // S5: the cache volume is SHARED by every run against this source repo (`CARGO_HOME` and
            // `CARGO_TARGET_DIR` live inside it), so the container run is serialized per volume. The
            // guard is taken and released inside `run_verify_serialized`, i.e. it spans the container
            // run only — never the edit/review turns around it. Lock order is fixed: `implement
            // --resume` already holds the per-run operation lock when the loop reaches here, and
            // nothing acquires an operation lock while the cache-volume guard is alive (full analysis
            // on `verify::run_verify_serialized`).
            let lock_dir =
                match verify::cache_volume_lock_dir(std::path::Path::new(clone_cwd.as_str())) {
                    Ok(dir) => dir,
                    Err(error) => {
                        eprintln!("[implement] verify: cache lock home unavailable: {error}");
                        return verify::cache_failure(format!(
                            "cache lock home unavailable: {error}"
                        ));
                    }
                };
            let outcome = verify::run_verify_serialized(
                vcfg,
                Some(profile),
                clone_cwd,
                &cache_vol,
                &docker_runner,
                16 * 1024,
                activity,
                &lock_dir,
                run,
                owner,
            );
            if let verify::VerifyOutcome::Ran(ref verdict) = outcome {
                for r in &verdict.results {
                    if !r.ok {
                        eprintln!("[implement] verify: {} failed:\n{}", r.name, r.output);
                    }
                }
            }
            outcome
        }
    }
}

/// Warm the impl-lsp dep cache through verify's registries-only egress. Best-effort: failures degrade
/// in-container nav but never block the implement flow. Returns the cache name on success for later mounts.
/// Returns `None` immediately when `profile` is `None` (`--lang none`).
pub(crate) fn warm_lsp_deps_step(
    verify_cfg: &Option<Result<verify::VerifyConfig, config::ConfigError>>,
    profile: Option<&bridge_core::profile::LanguageProfile>,
    repo: &std::path::Path,
    clone: &std::path::Path,
    read_only: bool,
) -> Option<String> {
    let profile = profile?;
    let warn = |reason: String| {
        eprintln!(
            "[implement] lsp warm-deps skipped/failed: {reason} — in-container nav will be workspace-only"
        );
    };
    let vcfg = match verify_cfg {
        None => {
            warn("no [verify] block".into());
            return None;
        }
        Some(Err(e)) => {
            warn(format!("verify config error: {e:?}"));
            return None;
        }
        Some(Ok(vcfg)) => vcfg,
    };
    let (network, proxy) = match &vcfg.egress {
        bridge_core::domain::EgressPolicy::Locked { network, proxy, .. } => {
            (network.clone(), proxy.clone())
        }
        bridge_core::domain::EgressPolicy::Open => {
            warn("verify egress is open; locked network+proxy required".into());
            return None;
        }
    };
    // Key the cache on the SOURCE repo (mirrors verify::run_verify_step) so it is REUSED across runs and
    // bounded to one volume per repo. Keying on the per-run quarantine `clone` (a fresh nonce each run)
    // would never reuse the "warmed" deps AND orphan a GB-scale named volume every run (review BLOCKER).
    let repo_canon = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let cache_vol =
        verify::cache_volume_name(&profile.warm_cache_base, &repo_canon.to_string_lossy());
    // The fetch still runs IN the clone (its Cargo.lock == the source repo's at base_ref).
    let clone_canon = std::fs::canonicalize(clone).unwrap_or_else(|_| clone.to_path_buf());
    let clone_canon = clone_canon.to_string_lossy();
    let egress = implement::WarmEgress { network, proxy };
    let binding = profile.cache_binding(bridge_core::profile::CacheCtx::Fetch, &cache_vol, "");
    // Honor the [verify] runtime+image so the warm fetch tracks the same runtime as the rest of the
    // pipeline (the shipped podman config sets runtime="podman"; hardcoding docker silently degraded it).
    let runtime = vcfg.runtime.as_deref().unwrap_or("docker");
    let image = profile.image.as_deref().unwrap_or(&vcfg.image);
    let (program, argv) = implement::compose_warm_fetch(
        runtime,
        image,
        &clone_canon,
        &binding,
        &profile.fetch_cmd,
        &egress,
        read_only,
    );
    eprintln!("[implement] lsp warm-deps: fetching deps into {cache_vol}");
    // F-1 item 2: this volume is SHARED by every run against this source repo (the S5 defect one volume
    // over — `warm_lsp_deps_step` wrote it with no lock). Serialize the container run per volume exactly
    // like verify's cache-volume lock (same persistent-lock primitive, existing lease namespace, same
    // wait-not-fail + degrade-loudly contract), under the distinct `warm-` prefix so the two lock
    // families never collide.
    let lock_dir = bridge_core::liveness::lease_dir();
    match verify::run_warm_fetch_serialized(&cache_vol, &docker_runner, &lock_dir, &program, &argv)
    {
        Ok((0, _)) => {
            eprintln!("[implement] lsp warm-deps: ok ({cache_vol})");
            Some(cache_vol)
        }
        Ok((exit, output)) => {
            warn(format!(
                "fetch exited {exit}: {}",
                verify::truncate_output(&output, 4096).trim()
            ));
            None
        }
        Err(e) => {
            warn(format!("runner error: {e}"));
            None
        }
    }
}

/// Pure: the runtimes whose `probe` reports them unavailable. Injectable for tests.
pub(crate) fn missing_runtimes(
    runtimes: &std::collections::BTreeSet<String>,
    probe: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    runtimes.iter().filter(|rt| !probe(rt)).cloned().collect()
}

/// Production probe: `<runtime> info` exits 0 within a bound. BOUNDED so a wedged probe (half-started
/// `podman machine`) can't hang startup — on timeout it kills the child and reports "unavailable" (a warn,
/// not enforcement). Only ever invoked on an ALLOWLISTED runtime (see `preflight_runtimes`), never on a
/// config-named binary the allowlist would reject.
pub(crate) fn runtime_responds(runtime: &str) -> bool {
    bridge_core::control_command::output_until(
        std::process::Command::new(runtime).arg("info"),
        std::time::Instant::now() + Duration::from_secs(5),
        bridge_core::control_command::OutputPolicy::DISCARD,
    )
    .is_ok_and(|out| out.status.success())
}

/// Warn-level preflight (NOT enforcement — the allowlist/S3 + the verify gate are the hard gates). Collects
/// the distinct container runtimes a snapshot's sandboxes (+ an optional, already-gated verify runtime) use,
/// **restricts to allowlisted runtimes**, probes each (bounded), and warns on any that don't respond. The
/// allowlist restriction is a SECURITY requirement: probing a non-allowlisted, config-named runtime would
/// EXECUTE that binary outside the allowlist — instead such a runtime is left for S3/the gate to reject
/// loudly. A host-only config (no sandboxes, allowlisted verify) probes nothing.
pub(crate) fn preflight_runtimes(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    verify_runtime: Option<&str>,
) {
    let runtimes = runtimes_to_probe(snapshot, verify_runtime);
    for rt in missing_runtimes(&runtimes, &runtime_responds) {
        tracing::warn!(target: "a2a_bridge",
            runtime = %rt,
            "configured container runtime '{rt}' did not respond to `{rt} info` — is it installed and (for podman) is `podman machine` started?"
        );
    }
}

/// The runtimes preflight may probe: the distinct sandbox runtimes (+ an optional already-gated verify
/// runtime), RESTRICTED to the allowlist. PURE — the security boundary (never probe a non-allowlisted,
/// config-named binary) is unit-tested here.
pub(crate) fn runtimes_to_probe(
    snapshot: &bridge_core::domain::RegistrySnapshot,
    verify_runtime: Option<&str>,
) -> std::collections::BTreeSet<String> {
    let mut runtimes: std::collections::BTreeSet<String> = snapshot
        .entries
        .iter()
        .filter_map(|e| e.sandbox.as_ref().map(|sb| sb.runtime().to_string()))
        .collect();
    if let Some(rt) = verify_runtime {
        runtimes.insert(rt.to_string());
    }
    runtimes.retain(|rt| snapshot.allowed_cmds.iter().any(|c| c == rt));
    runtimes
}

/// Resolve `<base><suffix>` from the loaded workflows; warn + fall back to the base (standard) workflow
/// when the variant is absent. Slice presence still follows the TIER, not the resolved workflow.
pub(crate) fn variant_or_fallback(
    wf_map: &std::collections::HashMap<
        bridge_core::ids::WorkflowId,
        std::sync::Arc<bridge_workflow::graph::WorkflowGraph>,
    >,
    base: &bridge_core::ids::WorkflowId,
    suffix: &str,
) -> bridge_core::ids::WorkflowId {
    match bridge_core::ids::WorkflowId::parse(format!("{}{}", base.as_str(), suffix))
        .ok()
        .filter(|id| wf_map.contains_key(id))
    {
        Some(id) => id,
        None => {
            eprintln!(
                "[implement] review: no {}{} variant; falling back to standard workflow",
                base.as_str(),
                suffix
            );
            base.clone()
        }
    }
}

/// PURE. The production git args for review-depth sizing. Force rename detection so pure renames do not
/// degrade into full delete+add hunks when repo config disables `diff.renames`.
pub(crate) fn review_sizing_diff_args(base_sha: &str, head_sha: &str) -> Vec<String> {
    vec![
        "-c".into(),
        "core.fsmonitor=false".into(),
        "-c".into(),
        "core.quotePath=false".into(),
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--find-renames".into(),
        format!("{base_sha}..{head_sha}"),
    ]
}

/// PURE. Resume depth precedence: no `--depth` (None) uses the checkpoint's stored depth; an explicit
/// `--depth` overrides and becomes the new persisted depth (`Some(Auto)` clears a forced checkpoint).
pub(crate) fn resolve_resume_depth(
    flag: Option<review::Depth>,
    checkpoint: Option<&str>,
) -> review::Depth {
    match flag {
        None => review::Depth::from_forced_str(checkpoint),
        Some(d) => d,
    }
}

/// Run the B2b-3a review once (total). Returns `(outcome, synth_body)`. Fresh `CancellationToken` + `select!`
/// timeout→cancel→keep-drain PER call (so the `:ro` reaper still fires on a timed-out attempt). `run_id` is
/// qualified by `attempt`. `depth` selects the workflow tier (Auto=size-based; Forced overrides). `slice`
/// provides optional prism code-nav context for standard-tier reviews (degrades to None on failure).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_review_step(
    review_cfg: &Option<Result<config::ReviewConfig, config::ConfigError>>,
    wf_map: &std::collections::HashMap<
        bridge_core::ids::WorkflowId,
        std::sync::Arc<bridge_workflow::graph::WorkflowGraph>,
    >,
    executor: &bridge_workflow::executor::WorkflowExecutor,
    task: &str,
    base_sha: &str,
    head_sha: &str,
    clone_cwd: &bridge_core::SessionCwd,
    task_id: &str,
    attempt: u32,
    verify_outcome: &verify::VerifyOutcome,
    depth: review::Depth,
    slice: &dyn slice::SliceRunner,
    telemetry: Arc<ImplementAttemptTelemetry>,
    custody_cfg: &bridge_controller::custody_push::CustodyConfig,
    evidence_cfg: &bridge_controller::evidence::EvidenceConfig,
) -> (review::ReviewOutcome, String) {
    let rcfg = match review_cfg {
        None => return (review::ReviewOutcome::NotConfigured, String::new()),
        Some(Err(e)) => {
            eprintln!("[implement] review: config error: {e:?}");
            return (review::ReviewOutcome::ConfigError, String::new());
        }
        Some(Ok(c)) => c,
    };

    // Size the committed diff (auto recompute each attempt). git/parse/timeout failure → standard (safe).
    let clone_path = std::path::Path::new(clone_cwd.as_str());
    if let Err(e) = implement::guard_clone(clone_path) {
        return (review::ReviewOutcome::Refused(e), String::new());
    }
    let sizing_command = match implement::clone_git_command(clone_path) {
        Ok(command) => command,
        Err(error) => {
            return (
                review::ReviewOutcome::Refused(error.to_string()),
                String::new(),
            );
        }
    };
    let sizing: Option<(usize, usize)> = match tokio::time::timeout(
        rcfg.slice_timeout,
        tokio::process::Command::from(sizing_command)
            .kill_on_drop(true)
            .args(review_sizing_diff_args(base_sha, head_sha))
            .output(),
    )
    .await
    {
        Ok(Ok(o)) if o.status.success() => Some(review::parse_diff_for_depth(
            &String::from_utf8_lossy(&o.stdout),
        )),
        _ => {
            eprintln!(
                "[implement] review: diff sizing failed or timed out; sizing unknown → standard tier"
            );
            None
        }
    };
    let tier = depth.resolve(
        sizing,
        rcfg.light_max_lines,
        rcfg.light_max_files,
        rcfg.thorough_min_lines,
        rcfg.thorough_min_files,
    );

    // Slice prep for non-light tiers; write under .git/ (survives reset/clean). Degrade to None.
    let runid = format!("{task_id}-{attempt}");
    let slice_ref: Option<String> = if tier != review::Tier::Light {
        let refp = review::slice_ref_path(clone_path, &runid);
        match slice
            .produce(
                clone_path,
                base_sha,
                head_sha,
                &rcfg.slice_cmd,
                rcfg.slice_timeout,
            )
            .await
        {
            Err(e) => return (review::ReviewOutcome::Refused(e), String::new()),
            Ok(Some(body)) => match slice::write_slice(&refp, &body, rcfg.slice_max_bytes) {
                Ok(()) => Some(format!(".git/a2a-bridge/review-slices/slice-{runid}.md")),
                Err(e) => {
                    eprintln!("[implement] review: slice write failed: {e}; continuing sliceless");
                    None
                }
            },
            Ok(None) => {
                eprintln!("[implement] review: prism slice unavailable; continuing sliceless");
                None
            }
        }
    } else {
        None
    };

    if let Err(e) = implement::guard_clone(clone_path) {
        return (review::ReviewOutcome::Refused(e), String::new());
    }
    // Select the workflow variant by tier: standard → base; light/thorough → <base>-<suffix> (fallback+warn).
    let graph_id = match tier {
        review::Tier::Standard => rcfg.workflow.clone(),
        review::Tier::Light | review::Tier::Thorough => {
            variant_or_fallback(wf_map, &rcfg.workflow, review::tier_workflow_suffix(tier))
        }
    };
    let Some(graph) = wf_map.get(&graph_id).cloned() else {
        return (review::ReviewOutcome::NotLoaded, String::new());
    };
    let input = review::build_review_input(
        task,
        base_sha,
        head_sha,
        slice_ref.as_deref(),
        verify_outcome,
    );
    let mut ctx = bridge_workflow::executor::WorkflowRunContext {
        session_cwd: Some(clone_cwd.clone()),
        make_rich_sink: Some(telemetry.clone()),
        ..bridge_workflow::executor::WorkflowRunContext::default()
    };
    let token = tokio_util::sync::CancellationToken::new();
    let publication = if custody_cfg.review_history {
        let result = implement_resume::load_checkpoint(clone_path).and_then(|ck| {
            let invocation = bridge_controller::evidence::begin_revision_review(
                clone_path,
                &ck,
                custody_cfg,
                evidence_cfg,
                graph_id.as_str(),
                attempt,
                head_sha,
            )?;
            Ok((ck, invocation))
        });
        match result {
            Ok(value) => Some(value),
            Err(e) => {
                return (
                    review::ReviewOutcome::Refused(format!("review history: {e}")),
                    String::new(),
                )
            }
        }
    } else {
        None
    };
    let review_snapshot = if publication.is_some() {
        match bridge_controller::evidence::ReviewSnapshot::new(clone_path, head_sha) {
            Ok(snapshot) => {
                match snapshot.cwd() {
                    Ok(cwd) => ctx.session_cwd = Some(cwd),
                    Err(e) => return (review::ReviewOutcome::Refused(e), String::new()),
                }
                Some(snapshot)
            }
            Err(e) => return (review::ReviewOutcome::Refused(e), String::new()),
        }
    } else {
        None
    };
    let invocation = publication
        .as_ref()
        .map(|(_, id)| *id)
        .or_else(|| bridge_controller::evidence::begin_review(clone_path).ok());
    let mut diagnostic = bridge_workflow::executor::WorkflowDiagnosticContext::new(
        ctx,
        Arc::new(bridge_core::diagnostics::NoopDiagnosticObserverFactory),
    );
    if let Some((accounting, owner)) = &telemetry.accounting {
        diagnostic = diagnostic.with_accounting(
            bridge_workflow::accounting::WorkflowAccountingInvocationV1::new(
                accounting.clone(),
                owner.clone(),
                graph_id,
            ),
        );
    }
    let stream = executor.run_from_with_accounting_failures(
        graph,
        input,
        format!("impl-review-{task_id}-{attempt}"),
        token.clone(),
        Default::default(),
        None,
        diagnostic,
    );
    eprintln!("[implement] review: running implement-review (attempt {attempt})");
    let mut drain = std::pin::pin!(drain_review(stream, telemetry.as_ref()));
    let mut timed_out = false;
    let (completed, synth, reviewers_failed) = tokio::select! {
        r = &mut drain => r,
        _ = tokio::time::sleep(rcfg.timeout) => {
            eprintln!("[implement] review: timed out after {:?}", rcfg.timeout);
            timed_out = true;
            token.cancel();
            (&mut drain).await
        }
    };
    let snapshot_valid = review_snapshot
        .as_ref()
        .is_none_or(|s| s.validate(head_sha).is_ok());
    if publication.is_none() && completed && !timed_out {
        if let Some(invocation) = invocation {
            if let Err(e) = bridge_controller::evidence::complete_review(
                clone_path, attempt, invocation, &synth,
            ) {
                eprintln!("[evidence] warning: review persistence: {e}");
            }
        }
    }
    if let Some((ck, invocation)) = publication {
        if let Err(e) = bridge_controller::evidence::finish_revision_review(
            clone_path,
            &ck,
            evidence_cfg,
            invocation,
            completed && !timed_out && snapshot_valid,
            &synth,
        ) {
            return (
                review::ReviewOutcome::Refused(format!("review history: {e}")),
                synth,
            );
        }
    }
    if !snapshot_valid {
        return (
            review::ReviewOutcome::Refused(
                "review snapshot changed; labels remain incomplete".into(),
            ),
            synth,
        );
    }
    if !completed || timed_out {
        return (review::ReviewOutcome::Incomplete, String::new());
    }
    let (verdict, summary) = review::parse_verdict(&synth);
    if !matches!(verdict, review::Verdict::Approve) {
        eprintln!(
            "[implement] review {verdict:?}:\n{}",
            verify::truncate_output(&synth, rcfg.max_output_bytes)
        );
    }
    (
        review::ReviewOutcome::Ran {
            verdict,
            summary,
            reviewers_failed,
        },
        synth,
    )
}

/// The production `tweak::TweakEffects`: the real verify/review/fix turns. Borrows the loop's setup for its
/// lifetime; `fix` is only called when `fix_graph` is `Some` (the loop guards with `fix_available`).
pub(crate) fn direct_diagnostic_observer() -> Arc<dyn bridge_core::ports::DiagnosticObserver> {
    Arc::new(
        bridge_core::diagnostics::InMemoryDiagnosticObserver::new(64)
            .expect("direct diagnostic capacity is nonzero"),
    )
}

/// The agent's own last message, recovered from the session rollout the container now leaves
/// behind under the clone.
///
/// Three of `implement`'s four terminals — `Abort`, `NoCommitClean`, `NoCommitDirty` — used to
/// report only a path. When an agent stopped deliberately (a spec instruction it could not
/// satisfy, a cap it was told to respect), the operator saw `made no changes` and an `Ok(())`
/// exit, and the reason was discarded even though the agent had stated it plainly. That cost a
/// real misdiagnosis: two null runs were attributed to spec size before the persisted rollout
/// showed the agent had been blocked on a file that does not exist inside the container.
///
/// Best-effort by construction. The rollout is written by codex-acp; an agent that writes no
/// rollout simply yields `None` and the caller says so. Never fails a run.
pub(crate) fn last_agent_message(clone: &std::path::Path) -> Option<String> {
    const MAX_LINE: usize = 1 << 20;
    const MAX_CHARS: usize = 1200;

    let root = clone.join(".git").join("a2a-bridge").join("codex-sessions");
    // Newest rollout under the date-partitioned tree.
    let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                let when = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                if newest.as_ref().is_none_or(|(best, _)| when >= *best) {
                    newest = Some((when, path));
                }
            }
        }
    }
    let (_, path) = newest?;

    use std::io::BufRead as _;
    let file = std::fs::File::open(&path).ok()?;
    let mut last: Option<String> = None;
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        if line.len() > MAX_LINE || !line.contains("\"agent_message\"") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let payload = &value["payload"];
        if payload["type"] == "agent_message" {
            if let Some(message) = payload["message"].as_str() {
                last = Some(message.to_string());
            }
        }
    }
    last.map(|message| {
        let trimmed = message.trim();
        if trimmed.chars().count() > MAX_CHARS {
            let head: String = trimmed.chars().take(MAX_CHARS).collect();
            format!("{head}… [truncated]")
        } else {
            trimmed.to_string()
        }
    })
}

/// Print the agent's parting message under a terminal that produced no commit, so a deliberate
/// refusal is legible instead of looking like a silent no-op.
pub(crate) fn report_agent_reply(clone: &std::path::Path) {
    match last_agent_message(clone) {
        Some(message) => eprintln!("[implement] agent's last message:\n{message}"),
        None => eprintln!(
            "[implement] no agent message recovered from {}",
            clone.join(".git/a2a-bridge/codex-sessions").display()
        ),
    }
}

pub(crate) async fn run_direct_implement_turn(
    runner: &dyn turn::TurnRunner,
    session: &bridge_core::ids::SessionId,
    parts: Vec<bridge_core::domain::Part>,
    telemetry: &ImplementAttemptTelemetry,
) -> bool {
    run_implement_turn(runner, session, parts, telemetry, "implement_edit").await
}

pub(crate) async fn run_implement_turn(
    runner: &dyn turn::TurnRunner,
    session: &bridge_core::ids::SessionId,
    parts: Vec<bridge_core::domain::Part>,
    telemetry: &ImplementAttemptTelemetry,
    role: &str,
) -> bool {
    let turn = match telemetry.next_direct_turn(session) {
        Ok(turn) => turn,
        Err(error) => {
            eprintln!("[implement] turn telemetry setup failed: {error:?}");
            return false;
        }
    };
    if telemetry.accounting.is_some() && telemetry.warm_accounting.lock().unwrap().is_none() {
        telemetry.record_accounting_failure(BridgeError::StoreFailure.into());
        return false;
    }
    if let Some(accounting) = telemetry.warm_turn_accounting(role) {
        let result = runner
            .run_turn_accounted_v1(
                session,
                parts,
                direct_diagnostic_observer(),
                turn,
                accounting,
            )
            .await;
        for failure in result.failures {
            telemetry.record_accounting_failure(failure);
        }
        result.completed
    } else {
        runner
            .run_turn_with_telemetry(session, parts, direct_diagnostic_observer(), turn)
            .await
    }
}

pub(crate) struct ImplementAttemptTelemetry {
    pub(crate) factory: bridge_core::attempt_activity::AttemptTelemetrySinkFactory,
    next_generation: std::sync::Mutex<u64>,
    accounting: Option<(
        bridge_core::accounting::AccountingV1,
        bridge_core::ids::AttemptIdentity,
    )>,
    warm_accounting: std::sync::Mutex<Option<turn::WarmTurnAccountingV1>>,
    pub(crate) accounting_failures:
        std::sync::Mutex<Vec<bridge_core::translator::AccountingFailureV1>>,
}

impl ImplementAttemptTelemetry {
    pub(crate) fn new(attempt_id: &str) -> Arc<Self> {
        Arc::new(Self {
            factory: bridge_core::attempt_activity::AttemptTelemetrySinkFactory::new(attempt_id),
            next_generation: std::sync::Mutex::new(1),
            accounting: None,
            warm_accounting: Default::default(),
            accounting_failures: Default::default(),
        })
    }

    /// Admit durable ownership before any implementation backend preparation. Legacy
    /// checkpoints acquire ownership here without backfilling historical charges.
    pub(crate) fn admit(
        task_id: &str,
        billing: Arc<dyn bridge_core::accounting::BillingIdentityProviderV1>,
        store_path: Option<&str>,
        base: &Path,
        clone: &Path,
    ) -> Result<Arc<Self>, BoxError> {
        let owner = implement_resume::admit_accounting_owner(clone)?;
        let store = match store_path {
            Some(path) => {
                let path = Path::new(path);
                SqliteStore::open_shared_history(&base.join(path))
            }
            None => bridge_store::sqlite::select_platform_history()
                .and_then(|selection| selection.open_concurrent()),
        }
        .map_err(|error| {
            format!(
                "implement: accounting storage unavailable ({})",
                error.reason.as_str()
            )
        })?;
        let mut telemetry = Self::new(task_id);
        Arc::get_mut(&mut telemetry)
            .expect("new attempt telemetry")
            .accounting = Some((
            bridge_core::accounting::AccountingV1 {
                billing: Some(billing),
                ..bridge_core::accounting::AccountingV1::new(Arc::new(store))
            },
            owner,
        ));
        Ok(telemetry)
    }

    async fn prepare_warm(
        &self,
        agent: &bridge_core::ids::AgentId,
        spec: &bridge_core::domain::SessionSpec,
        role: &str,
    ) -> Result<Option<turn::WarmTurnAccountingV1>, BridgeError> {
        let Some((accounting, owner)) = &self.accounting else {
            return Ok(None);
        };
        let mut context = turn::WarmTurnAccountingV1 {
            accounting: accounting.clone(),
            owner: owner.clone(),
            attribution: bridge_core::accounting::UsageAttributionV1 {
                agent: agent.as_str().into(),
                attempt_kind: role.into(),
                effective_model: spec.config.model.clone(),
                effective_effort: spec
                    .config
                    .effort
                    .map(|e| format!("{e:?}").to_ascii_lowercase()),
                effective_mode: spec.config.mode.clone(),
                ..Default::default()
            },
            prepared: None,
        };
        context.prepared = Some(context.prepare().await?);
        Ok(Some(context))
    }

    async fn setup_result<T>(
        &self,
        result: Result<T, BoxError>,
        context: &mut Option<turn::WarmTurnAccountingV1>,
    ) -> Result<T, BoxError> {
        if let Err(error) = &result {
            if let Some(prepared) = context.as_mut().and_then(|c| c.prepared.take()) {
                let original = error
                    .downcast_ref::<BridgeError>()
                    .cloned()
                    .unwrap_or(BridgeError::FrameError);
                self.record_accounting_failure(prepared.reject_preparation(original).await);
            }
        }
        result
    }

    fn warm_turn_accounting(&self, role: &str) -> Option<turn::WarmTurnAccountingV1> {
        let mut guard = self.warm_accounting.lock().unwrap();
        guard.as_mut().map(|context| {
            let mut attribution = context.attribution.clone();
            attribution.attempt_kind = role.into();
            turn::WarmTurnAccountingV1 {
                accounting: context.accounting.clone(),
                owner: context.owner.clone(),
                attribution,
                prepared: context.prepared.take(),
            }
        })
    }

    fn record_accounting_failure(&self, failure: bridge_core::translator::AccountingFailureV1) {
        eprintln!("[implement] accounted failure: {failure:?}");
        self.accounting_failures.lock().unwrap().push(failure);
    }

    async fn settle_unused_preparation(&self) {
        let prepared = self
            .warm_accounting
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|c| c.prepared.take());
        if let Some(prepared) = prepared {
            if let Err(error) = prepared.into_attempt().preparation_failed().await {
                self.record_accounting_failure(error.into());
            }
        }
    }

    pub(crate) fn recorder(&self) -> Arc<dyn bridge_core::attempt_activity::AttemptRecorder> {
        self.factory.recorder()
    }

    pub(crate) fn evidence(
        &self,
    ) -> Arc<bridge_core::terminal_evidence::WorkflowTurnEvidenceCollector> {
        self.factory.evidence()
    }

    fn next_direct_turn(
        &self,
        session: &bridge_core::ids::SessionId,
    ) -> Result<turn::RecordedTurnTelemetry, BridgeError> {
        let generation = {
            let mut next = self
                .next_generation
                .lock()
                .map_err(|_| BridgeError::FrameError)?;
            let current = *next;
            match current.checked_add(1) {
                Some(value) => *next = value,
                None => self.factory.recorder().mark_overflowed(),
            }
            current
        };
        let turn_id = bridge_core::attestation::generate_turn_id()?;
        let (activity, terminal_evidence) = self.factory.telemetry_for_exact_turn(
            bridge_core::terminal_evidence::EvidenceCapability::Unsupported,
            generation,
            session.as_str(),
            turn_id.as_str(),
        )?;
        Ok(turn::RecordedTurnTelemetry {
            activity,
            terminal_evidence,
            turn_meta: Some(bridge_core::permission::TurnMeta {
                context_id: bridge_core::ids::ContextId::parse(session.as_str().to_string())?,
                generation,
                op: bridge_core::ids::OperationId::parse(format!(
                    "implement-provider-{generation}"
                ))?,
                turn_id,
                requested_mode: bridge_core::attestation::HarvestSanitizationMode::Off,
                prefix_attestation_request:
                    bridge_core::attestation::PrefixAttestationRequest::Disabled,
                liveness: bridge_core::turn_liveness::TurnLivenessRequestV1::default(),
            }),
        })
    }
}

impl bridge_core::ports::RichEventSinkFactory for ImplementAttemptTelemetry {
    fn make(&self, node: &bridge_core::ids::NodeId) -> Arc<dyn bridge_core::ports::RichEventSink> {
        bridge_core::ports::RichEventSinkFactory::make(&self.factory, node)
    }

    fn monotonic_clock(&self) -> Option<Arc<dyn bridge_core::attempt_activity::MonotonicClock>> {
        Some(self.factory.clock())
    }
}

pub(crate) fn push_custody_checkpoint(
    clone: &Path,
    cfg: &bridge_controller::custody_push::CustodyConfig,
    sha: Option<&str>,
) {
    if !cfg.push {
        return;
    }
    let Ok(mut ck) = implement_resume::load_checkpoint(clone) else {
        eprintln!("[custody] warning: checkpoint unavailable");
        return;
    };
    let head;
    let sha = match sha {
        Some(sha) => sha,
        None => {
            let out = implement::run_clone_git(
                clone,
                &[
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "rev-parse",
                    "--verify",
                    "HEAD",
                ],
            );
            match out {
                Ok(out) if out.status.success() => {
                    head = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    &head
                }
                _ => {
                    eprintln!("[custody] warning: HEAD unavailable");
                    return;
                }
            }
        }
    };
    bridge_controller::custody_push::push_before_review_or_merge(clone, cfg, &mut ck, sha);
}

pub(crate) struct ProdEffects<'a> {
    pub(crate) verify_cfg: &'a Option<Result<verify::VerifyConfig, config::ConfigError>>,
    pub(crate) profile: Option<&'a bridge_core::profile::LanguageProfile>,
    pub(crate) review_cfg: &'a Option<Result<config::ReviewConfig, config::ConfigError>>,
    pub(crate) wf_map: &'a std::collections::HashMap<
        bridge_core::ids::WorkflowId,
        std::sync::Arc<bridge_workflow::graph::WorkflowGraph>,
    >,
    pub(crate) executor: &'a bridge_workflow::executor::WorkflowExecutor,
    /// B2b-3c: the warm turn runner + its ONE stable session — fix turns continue it (not the executor).
    pub(crate) runner: &'a dyn turn::TurnRunner,
    pub(crate) impl_session: &'a bridge_core::ids::SessionId,
    /// The fix node's prompt template (rendered with `{{input}}`); `None` ⇒ fix is never called.
    pub(crate) fix_template: Option<String>,
    pub(crate) clone_cwd: &'a bridge_core::SessionCwd,
    pub(crate) repo: &'a std::path::Path,
    pub(crate) task: &'a str,
    pub(crate) base_sha: &'a str,
    pub(crate) task_id: &'a str,
    pub(crate) telemetry: Arc<ImplementAttemptTelemetry>,
    pub(crate) repository_ordinal: u64,
    pub(crate) last_head_sha: Option<String>,
    /// Adaptive review depth: Auto = size-based; Forced overrides the auto-selection.
    pub(crate) depth: review::Depth,
    /// F-1 item 1: the run identity + STABLE owner token (from `verify_sweep_target` — keyed on the
    /// source repo, never the per-run clone) verify containers are named/labeled with. `owner` is what
    /// lets a SIGKILLed bridge's verify orphan be found by the NEXT process's `recover_orphans`;
    /// `RunEndGuard` only covers THIS process's own clean-exit/panic path.
    pub(crate) run: &'a bridge_core::run_identity::RunHandle,
    pub(crate) verify_owner: &'a str,
    pub(crate) custody_cfg: &'a bridge_controller::custody_push::CustodyConfig,
    pub(crate) evidence_cfg: &'a bridge_controller::evidence::EvidenceConfig,
}

#[async_trait::async_trait]
impl tweak::TweakEffects for ProdEffects<'_> {
    async fn acquire_host_custody(&mut self) -> Result<(), String> {
        self.runner.acquire_host_custody().await
    }

    async fn verify(&mut self, _attempt: u32) -> verify::VerifyOutcome {
        let recorder = self.telemetry.recorder();
        run_verify_step(
            self.verify_cfg,
            self.profile,
            self.clone_cwd,
            self.repo,
            recorder.as_ref(),
            self.run,
            self.verify_owner,
        )
    }
    async fn review(
        &mut self,
        attempt: u32,
        head_sha: &str,
        verify_outcome: &verify::VerifyOutcome,
    ) -> (review::ReviewOutcome, String) {
        if self.last_head_sha.as_deref() != Some(head_sha) {
            self.repository_ordinal = self.repository_ordinal.saturating_add(1);
            self.last_head_sha = Some(head_sha.to_string());
            let _ = self.telemetry.recorder().record(
                bridge_core::attempt_activity::AttemptPhase::Checkout,
                bridge_core::attempt_activity::ActivityReason::RepositoryOrdinal,
                self.repository_ordinal,
            );
        }
        push_custody_checkpoint(
            Path::new(self.clone_cwd.as_str()),
            self.custody_cfg,
            Some(head_sha),
        );
        run_review_step(
            self.review_cfg,
            self.wf_map,
            self.executor,
            self.task,
            self.base_sha,
            head_sha,
            self.clone_cwd,
            self.task_id,
            attempt,
            verify_outcome,
            self.depth,
            &slice::ProdSliceRunner,
            self.telemetry.clone(),
            self.custody_cfg,
            self.evidence_cfg,
        )
        .await
    }
    async fn fix(&mut self, attempt: u32, input: &str) -> bool {
        let _ = self.telemetry.recorder().record(
            bridge_core::attempt_activity::AttemptPhase::Provider,
            bridge_core::attempt_activity::ActivityReason::PhaseTransition,
            u64::from(attempt).saturating_add(1),
        );
        // Continue the SAME warm session — no new container, no new ACP session (the continuity).
        let template = self
            .fix_template
            .as_deref()
            .expect("fix only called when fix_available");
        let vars: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::from([("input", input)]);
        let parts = vec![bridge_core::domain::Part {
            text: bridge_workflow::template::render(template, &vars),
        }];
        // Every fix turn is its own logical provider turn: a fresh bounded
        // local scope keeps its resetting provider counters comparable while
        // the attempt-global tally stays shared.
        run_implement_turn(
            self.runner,
            self.impl_session,
            parts,
            self.telemetry.as_ref(),
            "implement_fix",
        )
        .await
    }
}

pub(crate) struct WarmImpl {
    pub(crate) warm: Arc<dyn bridge_core::ports::AgentBackend>,
    pub(crate) rebuild: Arc<dyn resilient::WarmRebuild>,
    pub(crate) impl_session: bridge_core::ids::SessionId,
    pub(crate) session_spec: bridge_core::domain::SessionSpec,
    pub(crate) edit_template: String,
    pub(crate) fix_template: Option<String>,
}

pub(crate) struct ContainerWarmRebuild {
    ccfg: bridge_container::ContainerRwConfig,
    spawn: Arc<dyn bridge_container::ContainerSpawn>,
    owner: String,
}

#[async_trait::async_trait]
impl resilient::WarmRebuild for ContainerWarmRebuild {
    async fn rebuild(&self) -> Result<Arc<dyn bridge_core::ports::AgentBackend>, BridgeError> {
        let warm = bridge_container::ContainerRwBackend::new_warm(
            self.ccfg.clone(),
            self.spawn.clone(),
            self.owner.clone(),
        )
        .await?;
        Ok(Arc::new(warm) as Arc<dyn bridge_core::ports::AgentBackend>)
    }
}

/// Merge `env` (the selected profile's Lsp env) onto the impl agent's `lsp` MCP server spec.
/// Profile values WIN over any same-key config value.
/// Other specs (e.g. prism) are untouched. No-op if there is no `lsp` spec.
pub(crate) fn apply_lsp_env(
    specs: &mut [bridge_core::mcp::McpServerSpec],
    env: &[(String, String)],
) {
    if let Some(lsp) = specs.iter_mut().find(|s| s.name == "lsp") {
        // Profile env FIRST, then the config's non-overridden entries. Putting the selected-language
        // env ahead of the residual config env reproduces the pre-move render order byte-for-byte (the
        // old static config listed CARGO_* before LSP_MCP_LOG). Profile values WIN on key conflicts.
        let profile_keys: std::collections::HashSet<&str> =
            env.iter().map(|(k, _)| k.as_str()).collect();
        let mut merged: Vec<(String, bridge_core::mcp::McpEnvValueSourceV1)> = env
            .iter()
            .map(|(name, value)| (name.clone(), value.clone().into()))
            .collect();
        merged.extend(
            lsp.env
                .iter()
                .filter(|(k, _)| !profile_keys.contains(k.as_str()))
                .cloned(),
        );
        lsp.env = merged;
    }
}

/// Remove the `lsp` MCP server spec entirely (for `--lang none`: bare run, no in-container nav).
/// Other specs are untouched.
pub(crate) fn drop_lsp(specs: &mut Vec<bridge_core::mcp::McpServerSpec>) {
    specs.retain(|s| s.name != "lsp");
}

/// Inject the selected language profile's in-container LSP nav into a `container_rw` agent's `mcp` + sandbox
/// `volumes`: the profile's Lsp env (e.g. `CARGO_HOME=/cargo`, `CARGO_NET_OFFLINE=true`), the warmed dep
/// cache mount at `/cargo` (RO; only when `warm_cache_vol` is `Some` — i.e. the warm fetch succeeded), and a
/// writable per-repo target cache at `/lsp-target` (keyed on the SOURCE repo so it is reused, not leaked per
/// run). `profile == None` (`--lang none`) drops the lsp server. Shared by `build_warm_impl` (implement) and
/// the `run-workflow` pre-mutation so the two per-turn flows can't drift.
pub(crate) fn apply_warm_lsp(
    mcp: &mut Vec<bridge_core::mcp::McpServerSpec>,
    volumes: &mut Vec<String>,
    profile: Option<&bridge_core::profile::LanguageProfile>,
    warm_cache_vol: Option<&str>,
    repo: &std::path::Path,
) {
    let target_canon = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let target_vol =
        verify::cache_volume_name("a2a-impl-lsp-target", &target_canon.to_string_lossy());
    match profile {
        None => drop_lsp(mcp),
        Some(p) => {
            let lsp = p.cache_binding(
                bridge_core::profile::CacheCtx::Lsp,
                warm_cache_vol.unwrap_or(""),
                "",
            );
            apply_lsp_env(mcp, &lsp.env);
            if warm_cache_vol.is_some() {
                volumes.extend(lsp.mounts);
            }
        }
    }
    volumes.push(format!("{target_vol}:/lsp-target"));
}

/// Land the in-container agent's own session rollout under the clone so it survives teardown.
///
/// The warm implement loop shares ONE container and ONE agent session across the edit turn and every
/// fix turn, and the container is removed when the run ends. Codex writes its rollout to
/// `$CODEX_HOME/sessions`, which inside the container is `/root/.codex/sessions` — a path with no
/// mount behind it, so the entire multi-turn transcript is destroyed with the container. Host-side
/// agents (the reviewers) are unaffected: they write into the host `CODEX_HOME` and their rollouts
/// persist. The asymmetry meant a run that ended with `made no changes` left nothing to diagnose from.
///
/// This binds the clone's `.git/a2a-bridge/codex-sessions` over that directory, which is the same
/// trick the lsp MCP call log already uses: write under the clone's `.git/`, survive `--rm`, get
/// fetched at hand-off. `.git/` specifically, so the capture is invisible to `git status` and cannot
/// dirty the tree the diff is taken from.
///
/// S6 constrains volume DESTINATIONS from nesting under the sandbox `mount`; `/root/.codex/sessions`
/// is outside it, so this is a legal extra volume. It deliberately does NOT repoint `CODEX_HOME`,
/// which also anchors the mounted `auth.json`.
///
/// Best-effort: if the directory cannot be created the mount is skipped and the run proceeds. Losing
/// a transcript must never fail a dispatch.
pub(crate) fn apply_agent_session_capture(
    volumes: &mut Vec<String>,
    clone_cwd: &bridge_core::SessionCwd,
) {
    let host_dir = std::path::Path::new(clone_cwd.as_str())
        .join(".git")
        .join("a2a-bridge")
        .join("codex-sessions");
    if std::fs::create_dir_all(&host_dir).is_err() {
        tracing::warn!(target: "a2a_bridge",
            dir = %host_dir.display(),
            "could not create the agent session capture dir; the container transcript will not persist"
        );
        return;
    }
    volumes.push(format!("{}:/root/.codex/sessions", host_dir.display()));
}

/// Give the main write-capable agent process the selected profile's offline dependency environment.
/// The dependency volume is already mounted read-only by [`apply_warm_lsp`]; this only selects it for
/// shell commands by wrapping the inner ACP command as `env K=V ... <agent> <args>`. The wrapper is
/// applied only after a successful warm fetch, so a missing cache never shadows the image defaults.
pub(crate) fn apply_warm_writer_env(
    cmd: &mut String,
    args: &mut Vec<String>,
    profile: Option<&bridge_core::profile::LanguageProfile>,
    warm_cache_vol: Option<&str>,
) {
    let (Some(profile), Some(warm_cache_vol)) = (profile, warm_cache_vol) else {
        return;
    };
    let binding = profile.cache_binding(bridge_core::profile::CacheCtx::Writer, warm_cache_vol, "");
    if binding.env.is_empty() {
        return;
    }
    let inner_cmd = std::mem::replace(cmd, "env".to_string());
    let mut wrapped = Vec::with_capacity(binding.env.len() + args.len() + 2);
    wrapped.push("--".to_string());
    wrapped.extend(
        binding
            .env
            .into_iter()
            .map(|(name, value)| format!("{name}={value}")),
    );
    wrapped.push(inner_cmd);
    wrapped.append(args);
    *args = wrapped;
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_warm_impl(
    graph: &bridge_workflow::graph::WorkflowGraph,
    fix_graph: Option<&bridge_workflow::graph::WorkflowGraph>,
    snapshot: &bridge_core::domain::RegistrySnapshot,
    owner_config_path: &Path,
    run: &bridge_core::run_identity::RunHandle,
    policy: Arc<dyn PolicyEngine>,
    clone_cwd: &bridge_core::SessionCwd,
    task_id: &str,
    session_suffix: Option<&str>,
    impl_lsp_cache_vol: Option<&str>,
    profile: Option<&bridge_core::profile::LanguageProfile>,
    repo: &std::path::Path,
    telemetry: &ImplementAttemptTelemetry,
    role: &str,
) -> Result<WarmImpl, BoxError> {
    let impl_entry =
        resolve_impl_identity(graph, fix_graph, snapshot).map_err(|e| format!("implement: {e}"))?;
    let edit_template = graph.nodes[0].prompt_template.clone();
    let fix_template = fix_graph.map(|g| g.nodes[0].prompt_template.clone());
    let session_spec = bridge_core::domain::SessionSpec {
        config: bridge_core::domain::effective_config(&impl_entry, None),
        cwd: Some(clone_cwd.clone()),
    };
    let mut accounting = telemetry
        .prepare_warm(&impl_entry.id, &session_spec, role)
        .await?;
    // Fail fast with a clear message if the claude impl agent's mounted OAuth creds are already expired,
    // instead of spawning a container that crashes opaquely on session/prompt (the recurring footgun).
    if let Some(sb) = impl_entry.sandbox.as_ref() {
        telemetry
            .setup_result(
                implement::claude_cred_preflight(
                    impl_entry.cmd.as_deref(),
                    &sb.volumes,
                    implement::now_ms(),
                )
                .map_err(Into::into),
                &mut accounting,
            )
            .await?;
    }
    let mut ccfg = telemetry
        .setup_result(
            container_rw_cfg_from_entry(&impl_entry, run).map_err(Into::into),
            &mut accounting,
        )
        .await?;
    // Slice B: runtime-derived LSP nav mounts for the in-container implementor's rust-analyzer (these
    // back the lsp MCP server delivered into this container via the ADR-0028 CodexNative path).
    // These are NAMED volumes mounting at absolute container paths OUTSIDE the `:rw` repo mount, so they
    // never nest under it (the S6 concern is host paths under `mount`; the parse/validate S6 ran on the
    // static config). Appended here (post-snapshot) because the names are per-clone (NOT static, codex #1):
    //   - the warmed dep cache at /cargo, READ-ONLY (Task 1 offline proof: read-only is sufficient) — only
    //     when the warm fetch succeeded (else in-container nav degrades to workspace-only, as warned).
    //   - a writable target dir at /lsp-target so RA's own CARGO_TARGET_DIR persists per-repo across runs.
    // Keyed on the SOURCE repo (like the dep cache + verify), NOT the per-run clone — so it is REUSED and
    // bounded to one volume per repo (review BLOCKER: clone-keying never reuses + leaks a volume per run).
    apply_warm_lsp(
        &mut ccfg.mcp,
        &mut ccfg.sandbox.volumes,
        profile,
        impl_lsp_cache_vol,
        repo,
    );
    apply_warm_writer_env(&mut ccfg.cmd, &mut ccfg.args, profile, impl_lsp_cache_vol);
    apply_agent_session_capture(&mut ccfg.sandbox.volumes, clone_cwd);
    let warm_owner = container_owner(
        owner_config_path,
        ccfg.sandbox.mount.as_str(),
        impl_entry.id.as_str(),
    );
    let cspawn = Arc::new(AcpContainerSpawn {
        policy,
        permission_registry: None,
        perm_timeout_ms: 120_000,
    }) as Arc<dyn bridge_container::ContainerSpawn>;
    let warm = telemetry
        .setup_result(
            bridge_container::ContainerRwBackend::new_warm(
                ccfg.clone(),
                cspawn.clone(),
                warm_owner.clone(),
            )
            .await
            .map_err(Into::into),
            &mut accounting,
        )
        .await?;
    let session_id = match session_suffix {
        Some(suffix) => format!("implement-{task_id}-{suffix}"),
        None => format!("implement-{task_id}"),
    };
    let impl_session = telemetry
        .setup_result(
            bridge_core::ids::SessionId::parse(session_id).map_err(Into::into),
            &mut accounting,
        )
        .await?;
    telemetry
        .setup_result(
            warm.configure_session(&impl_session, &session_spec)
                .await
                .map_err(Into::into),
            &mut accounting,
        )
        .await?;
    *telemetry.warm_accounting.lock().unwrap() = accounting;

    Ok(WarmImpl {
        warm: Arc::new(warm) as Arc<dyn bridge_core::ports::AgentBackend>,
        rebuild: Arc::new(ContainerWarmRebuild {
            ccfg,
            spawn: cspawn,
            owner: warm_owner,
        }),
        impl_session,
        session_spec,
        edit_template,
        fix_template,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_warm_loop(
    clone: &Path,
    repo: &Path,
    branch: &str,
    task: &str,
    base_sha: &str,
    task_id: &str,
    sha: String,
    original_message: &str,
    handoff_subject: &str,
    start_attempt: u32,
    max_attempts: u32,
    fix_available: bool,
    runner: &resilient::ResilientWarm,
    impl_session: &bridge_core::ids::SessionId,
    clone_cwd: &bridge_core::SessionCwd,
    verify_cfg: &Option<Result<verify::VerifyConfig, config::ConfigError>>,
    profile: Option<&bridge_core::profile::LanguageProfile>,
    review_cfg: &Option<Result<config::ReviewConfig, config::ConfigError>>,
    wf_map: &std::collections::HashMap<
        bridge_core::ids::WorkflowId,
        std::sync::Arc<bridge_workflow::graph::WorkflowGraph>,
    >,
    executor: &bridge_workflow::executor::WorkflowExecutor,
    fix_template: Option<String>,
    prod_ckpt: &mut implement_resume::ProdCheckpoint,
    custody_cfg: &bridge_controller::custody_push::CustodyConfig,
    depth: review::Depth,
    telemetry: Arc<ImplementAttemptTelemetry>,
    run: &bridge_core::run_identity::RunHandle,
    verify_owner: &str,
    evidence_cfg: &bridge_controller::evidence::EvidenceConfig,
) -> implement_resume::ImplementPhase {
    let final_ = {
        let mut effects = ProdEffects {
            verify_cfg,
            profile,
            review_cfg,
            wf_map,
            executor,
            runner,
            impl_session,
            fix_template,
            clone_cwd,
            repo,
            task,
            base_sha,
            task_id,
            telemetry: telemetry.clone(),
            repository_ordinal: 0,
            last_head_sha: None,
            depth,
            run,
            verify_owner,
            custody_cfg,
            evidence_cfg,
        };
        tweak::run_tweak_loop(
            clone,
            branch,
            task,
            sha,
            original_message,
            start_attempt,
            max_attempts,
            fix_available,
            &mut effects,
            prod_ckpt,
        )
        .await
    };

    telemetry.settle_unused_preparation().await;

    let mut handoff = implement::handoff_text(
        &clone.to_string_lossy(),
        branch,
        &final_.sha,
        handoff_subject,
        &repo.to_string_lossy(),
    );
    handoff.push('\n');
    handoff.push_str(&verify::outcome_suffix(&final_.last_verify));
    handoff.push('\n');
    handoff.push_str(&review::outcome_suffix(&final_.last_review));
    handoff.push('\n');
    handoff.push_str(&tweak::loop_outcome_suffix(&final_.report));
    println!("{handoff}");

    let terminal = if final_.report.stop_reason == tweak::StopReason::Success {
        implement_resume::ImplementPhase::Approved
    } else {
        implement_resume::ImplementPhase::LoopStopped
    };
    let _ = telemetry.recorder().record(
        bridge_core::attempt_activity::AttemptPhase::TerminalStore,
        bridge_core::attempt_activity::ActivityReason::ProducerTerminal,
        1,
    );
    if let Some(terminal_checkpoint) =
        implement_resume::write_terminal(clone, prod_ckpt.ck.clone(), terminal)
    {
        telemetry.evidence().close_all();
        if let Some(tally) = telemetry.recorder().tally() {
            implement_resume::write_attempt_telemetry(
                clone,
                terminal_checkpoint,
                tally,
                telemetry.evidence().counts(),
            );
        }
    }
    let ck = implement_resume::load_checkpoint(clone).unwrap_or_else(|_| prod_ckpt.ck.clone());
    // A failed or incomplete fix can leave the writer running. Snapshot Git needs the same
    // runtime-confirmed custody as the loop's reset/commit operations.
    if runner.acquire_host_custody().await.is_ok() {
        finalize_implement_terminal(clone, custody_cfg, &ck, Some(terminal), evidence_cfg);
    } else {
        bridge_controller::custody_push::finalize_terminal_without_git(
            clone,
            custody_cfg,
            &ck,
            evidence_cfg,
        );
    }
    let _ = runner.retire().await;
    terminal
}

/// Explicit run-end worktree settlement on a HANDLED terminal path (R2f1b slice 2b2, S5).
///
/// `WorktreeRunEndGuard`'s `Drop` is a backstop, not a settlement: it is the moment the process
/// knows least about whether the run ended in a way it understands. Calling this on the normal
/// path makes the two distinguishable — a settled guard's `Drop` is a no-op, and a `Drop` that
/// still finds the guard unsettled during an unwind records exactly that rather than pretending a
/// settlement occurred.
///
/// Idempotent, and deliberately NOT installed at the `mcp` and `serve` sweep entry points: those
/// two install a boot sweep but no run-end guard at all, because they are long-running servers
/// with no run end to settle. That exclusion is named rather than silent.
pub(crate) fn settle_worktree_run_end<T>(
    guard: Option<&bridge_worktree::sweep::WorktreeRunEndGuard>,
    outcome: T,
) -> T {
    if let Some(guard) = guard {
        guard.settle();
    }
    outcome
}

pub(crate) fn post_landing_custody(
    clone: &Path,
    ck: &implement_resume::ImplementCheckpoint,
    custody: &bridge_controller::custody_push::CustodyConfig,
    evidence: &bridge_controller::evidence::EvidenceConfig,
) {
    push_custody_checkpoint(clone, custody, None);
    if let Err(error) =
        bridge_controller::evidence::write_run_archive(clone, ck, "merged", evidence)
    {
        eprintln!("[evidence] warning: archive not published: {error}");
    }
}

/// `implement --merge` sugar (ADR-0027): when the run ended `Approved`, land it via `merge_clone`
/// (Approved-only, `--force` n/a — `implement` has no `--force`) and exit with its code; a non-Approved
/// run prints `not merged:` and exits 2. Without `--merge`, returns `Ok(())` (plain implement unchanged).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn merge_after_loop(
    merge_requested: bool,
    outcome_phase: implement_resume::ImplementPhase,
    merge_cfg: Option<Result<merge::MergeConfig, config::ConfigError>>,
    custody_cfg: &bridge_controller::custody_push::CustodyConfig,
    evidence_cfg: &bridge_controller::evidence::EvidenceConfig,
    clone: &Path,
    root: &Path,
    onto: Option<&str>,
    custody_owner: &mut ImplementRunCustody,
    entry_runtimes: &[String],
) -> Result<(), BoxError> {
    if !merge_requested {
        return Ok(());
    }
    match outcome_phase {
        implement_resume::ImplementPhase::Approved => {
            // Confirm under the same lock held through preflight and landing, so a concurrent
            // resume cannot start a writer between the inventory and the first host Git.
            confirm_clone_containers_absent(entry_runtimes, clone).await?;
            let mcfg = merge_cfg
                .transpose()
                .map_err(|e| format!("implement --merge: {e}"))?;
            push_custody_checkpoint(clone, custody_cfg, None);
            let mut post = |clone: &Path, ck: &implement_resume::ImplementCheckpoint| {
                post_landing_custody(clone, ck, custody_cfg, evidence_cfg)
            };
            let mut hooks = merge::MergeHooks {
                custody: custody_cfg,
                evidence: evidence_cfg,
                post_landing: &mut post,
            };
            // Admission only borrows the caller's owner. Taking custody here leaves no fallible
            // admission step that could release the lock before the caller's run-end backstop.
            let operation = custody_owner
                .operation
                .take()
                .expect("implement operation custody");
            let outcome = merge::merge_clone_with_operation_lock(
                operation,
                mcfg.as_ref(),
                clone,
                root,
                onto,
                false,
                merge::MergeMode::ExactBase,
                Some(&mut hooks),
            );
            use std::io::Write;
            std::io::stdout().flush().ok();
            std::process::exit(outcome.code());
        }
        other => {
            eprintln!("not merged: run ended {other:?}, not Approved — resume/re-run the agent");
            std::process::exit(2);
        }
    }
}

pub(crate) fn write_implement_task_file(
    clone: &std::path::Path,
    spec: &bridge_core::task_spec::TaskSpec,
) -> Result<(), BoxError> {
    std::fs::write(
        clone.join(".git").join("A2A_TASK.md"),
        bridge_core::task_spec::body(spec).as_bytes(),
    )
    .map_err(|e| format!("implement: write task file: {e}").into())
}

/// `a2a-bridge implement --input <file|-> --repo <path>` — clone a quarantine, run the 1-node `implement-edit`
/// workflow on the ContainerRw `impl` agent (session_cwd = the clone), then commit + the bounded
/// review→tweak loop (B2b-3b) + the operator hand-off. The agent owns staging; the bridge owns the commit.
pub(crate) async fn implement_cmd(args: &[String]) -> Result<(), BoxError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{IMPLEMENT_USAGE}");
        return Ok(());
    }
    bridge_observ::init();
    let a = parse_implement_args(args)?;
    let config_path = a.config.clone();
    let merge_requested = a.merge;
    let onto = a.onto.clone();
    let depth = a.depth;
    let lang = a.lang;
    let strict_brief = a.strict_brief;
    let (input, repo, base_ref, workflow) = match a.mode {
        ImplementMode::Fresh {
            input,
            repo,
            base_ref,
            workflow,
        } => (input, repo, base_ref, workflow),
        ImplementMode::Resume { resume_id } => {
            return implement_resume_cmd(
                &resume_id,
                &config_path,
                merge_requested,
                onto.as_deref(),
                depth,
            )
            .await;
        }
    };
    let raw_input = read_input(&input)?;
    let brief_lint = bridge_core::brief_lint::lint_brief(
        &raw_input,
        bridge_core::brief_lint::BriefLintKind::Implement,
    );
    report_brief_lint("implement", &input, &brief_lint, strict_brief);
    enforce_strict_brief_lint("implement", &brief_lint, strict_brief)?;
    let spec = bridge_core::task_spec::validate_input(&raw_input)
        .map_err(|e| format!("implement: {e}"))?;
    let task = bridge_core::task_spec::body(&spec).to_string();

    // 1. config + canonical allowed_cwd_root (the ContainerRw mount anchor).
    let raw = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("implement: read config {:?}: {e}", config_path))?;
    let cfg =
        config::RegistryConfig::parse(&raw).map_err(|e| format!("implement: config parse: {e}"))?;
    governance_config::refuse_staged_execution(&cfg)?;
    let worktree_cfg = resolve_worktree_runtime_cfg(&cfg).map_err(|e| format!("implement: {e}"))?;
    let root = cfg
        .allowed_cwd_root
        .clone()
        .ok_or("implement: config needs allowed_cwd_root (the ContainerRw mount anchor)")?;
    let root = std::fs::canonicalize(&root)
        .map_err(|e| format!("implement: allowed_cwd_root {root:?}: {e}"))?;

    // R6: probe the EXISTING root for an enclosing worktree BEFORE creating .a2a-implement.
    implement::assert_dest_outside_worktree(&root)?;

    // D-4 admission floor (custody plan §2/§6): refuse to START a new run when the data volume has
    // less than `[storage].admission_floor_gib` (default 50) free. Checked on `root` — the volume that
    // will hold the quarantine clone, its build target, and every verify artifact this run produces —
    // and BEFORE `.a2a-implement` or the clone is created, so a refusal leaves no partial run behind.
    //
    // Deliberately not wired into resume, serve, or the workflow paths in this slice: D-4 gates
    // STARTING a new run, and a resume continues one that already exists (its clone is already on
    // disk, so refusing it would strand work rather than prevent it).
    storage_reap::admit_new_run(&root, cfg.storage.admission_floor_gib)
        .map_err(|e| format!("implement: {e}"))?;

    // B2b-3b: resolve the loop config PRE-CLONE so a malformed [implement] fails loud before any quarantine
    // clone is created. Absent → LoopConfig::default() (loop ON, max_attempts=3). `fix_graph` is resolved
    // later (it needs the loaded workflow map).
    let loop_cfg = cfg
        .implement
        .as_ref()
        .map(|t| t.to_config())
        .transpose()
        .map_err(|e| format!("implement: [implement] config: {e}"))?
        .unwrap_or_default();

    let impl_dir = root.join(".a2a-implement");
    std::fs::create_dir_all(&impl_dir)
        .map_err(|e| format!("implement: mkdir {impl_dir:?}: {e}"))?;

    // 2. task-id (collision-retry) + clone dest.
    let (task_id, clone) = {
        let mut chosen = None;
        for _ in 0..8 {
            let id = implement::task_id(std::process::id(), &implement::nonce(8));
            let dir = impl_dir.join(&id);
            if !dir.exists() {
                chosen = Some((id, dir));
                break;
            }
        }
        chosen.ok_or("implement: could not find a free task-id")?
    };

    // Lock the persistent sibling namespace before the clone exists. Keep custody through every
    // early return, writer generation, terminal finalizer and the optional merge handoff.
    let mut operation = ImplementRunCustody::acquire(&clone)?;

    // R9: resolve the base ref (or the source HEAD) to a SHA for determinism.
    let refname = base_ref.clone().unwrap_or_else(|| "HEAD".into());
    let rp = implement::run_git(Some(&repo), &["rev-parse", &refname])
        .map_err(|e| format!("implement: rev-parse {refname:?} in {:?}: {e}", repo))?;
    if !rp.status.success() {
        return Err(format!(
            "implement: base-ref {refname:?}: {}",
            String::from_utf8_lossy(&rp.stderr).trim()
        )
        .into());
    }
    let base_sha = String::from_utf8_lossy(&rp.stdout).trim().to_string();

    // 3. clone (committed-only) + checkout the base SHA + the task branch.
    implement::do_clone(&repo.to_string_lossy(), &clone.to_string_lossy())?;
    let branch = implement::branch_for(&task_id);
    let mut no_commit_checkpoint = implement_resume::ImplementCheckpoint {
        schema_version: implement_resume::SCHEMA_VERSION,
        resume_id: task_id.clone(),
        task_id: task_id.clone(),
        task_brief: task.clone(),
        source_repo: repo.clone(),
        clone_path: clone.clone(),
        config_path: config_path.clone(),
        branch: branch.clone(),
        base_ref: base_ref.clone(),
        base_commit: base_sha.clone(),
        current_commit: None,
        original_message: None,
        edit_workflow: workflow.clone(),
        fix_workflow: loop_cfg.fix_workflow.as_str().to_string(),
        loop_max_attempts: loop_cfg.max_attempts,
        review_invocation: 0,
        final_review: None,
        attempt_next: 1,
        forced_depth: depth.unwrap_or(review::Depth::Auto).to_forced_str(),
        resolved_lang: None,
        activity_tally: None,
        terminal_evidence_counts: None,
        phase: implement_resume::ImplementPhase::Abort,
        created_at_ms: implement_resume::now_ms(),
        updated_at_ms: implement_resume::now_ms(),
    };
    let mut refusal_finalizer = RefusedResumeFinalizer {
        clone: clone.clone(),
        ck: no_commit_checkpoint.clone(),
        cfg: cfg.custody.clone(),
        armed: true,
        clone_ready: false,
        abort: true,
        evidence: cfg.evidence.clone(),
    };
    // The terminal archive requires the admitted brief even if later config/setup fails.
    write_implement_task_file(&clone, &spec)?;
    let _clone_policy = bridge_controller::clone_config::ClonePolicyScope::install(
        &clone,
        loop_cfg.clone_config.clone(),
    )?;
    let co = implement::run_clone_git(&clone, &["checkout", "-q", &base_sha])
        .map_err(|e| format!("implement: checkout {base_sha}: {e}"))?;
    if !co.status.success() {
        return Err(format!(
            "implement: checkout {base_sha}: {}",
            String::from_utf8_lossy(&co.stderr).trim()
        )
        .into());
    }
    implement::do_checkout_branch(&clone, &branch)?;
    write_implement_brief_lint_artifact(&clone, &brief_lint, strict_brief);
    let pre = implement::head_sha(&clone)?;
    // Precompute the clone's SessionCwd ONCE (pre-commit, fallible here) — reused by the implement-edit
    // ctx, verify, and review so NO `SessionCwd::parse` runs after the commit (the hand-off must always
    // print). B2b-3a: removes the latent post-commit verify parse too.
    let clone_cwd = bridge_core::SessionCwd::parse(&clone.to_string_lossy())?;
    let _ = std::fs::remove_file(clone.join(".git").join("A2A_COMMIT_MSG")); // R13: strip before

    // 4. run the 1-node implement-edit workflow with session_cwd = the clone.
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    let wf_map = cfg
        .load_workflows(&base)
        .map_err(|e| format!("implement: workflow load: {e}"))?;
    let wf_id = bridge_core::ids::WorkflowId::parse(workflow.clone())
        .map_err(|e| format!("implement: workflow id {:?}: {e:?}", workflow))?;
    let graph = wf_map
        .get(&wf_id)
        .cloned()
        .ok_or_else(|| format!("implement: unknown workflow {:?}", workflow))?;
    // B2b-3b: resolve the fix workflow against the loaded map (None → FixUnavailable, a soft loop stop).
    let fix_graph = wf_map.get(&loop_cfg.fix_workflow).cloned();
    // B2b-2: parse [verify] NOW, before into_snapshot moves cfg. Owned + Clone, survives the move.
    let verify_cfg = cfg.verify.as_ref().map(|t| t.to_config());
    let profile = select_profile(&cfg, &lang, &repo)
        .map_err(|e| format!("implement: language profile: {e}"))?;
    // B2b-3a: parsed pre-commit (beside verify).
    let review_cfg = cfg.review.as_ref().map(|t| t.to_config());
    // ADR-0027: parsed pre-move (--merge sugar).
    let evidence_cfg = cfg.evidence.clone();
    let custody_cfg = cfg.custody.clone();
    custody_cfg.validate()?;
    let merge_cfg = cfg.merge.as_ref().map(|m| m.to_config());
    // Owner default: an absent --depth falls through to [review].default_depth (else Auto).
    let default_depth = match &review_cfg {
        Some(Ok(rc)) => rc.default_depth,
        _ => review::Depth::Auto,
    };
    let depth = depth.unwrap_or(default_depth);
    no_commit_checkpoint.forced_depth = depth.to_forced_str();
    no_commit_checkpoint.resolved_lang = Some(
        profile
            .as_ref()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "none".into()),
    );
    refusal_finalizer.ck = no_commit_checkpoint.clone();
    let billing = cfg.billing_provider_v1()?;
    let accounting_store_path = cfg.store.as_ref().map(|store| store.path.clone());
    let mut snapshot = cfg
        .into_snapshot()
        .map_err(|e| format!("implement: snapshot: {e}"))?;
    // Stamp the clone cwd into every entry's `session_cwd` so that codex's native MCP `{cwd}`
    // (baked at spawn from the static entry) points at the clone, not the launch cwd.  Mirrors
    // `run_workflow_cmd`'s ADR-0028 stamping exactly — stamping all entries is proven-safe there.
    for e in &mut snapshot.entries {
        e.session_cwd = Some(clone_cwd.as_str().to_string());
    }
    // Gate the [verify] runtime against the resolved allowlist: a non-allowlisted runtime rejects into
    // VerifyOutcome::ConfigError (verify never runs on the wrong engine). snapshot.allowed_cmds is the
    // verbatim resolved list (no duplicated union to drift). verify_cfg is owned, so this shadows it.
    let verify_cfg = config::gate_verify_runtime(verify_cfg, &snapshot.allowed_cmds);

    // Canonical config path: the owner token must match between the sweeps and the spawn factory.
    let owner_config_path =
        std::fs::canonicalize(&config_path).unwrap_or_else(|_| config_path.clone());
    // Increment A: ONE run identity + its flock lease for the whole command. The held lease IS the
    // liveness signal a concurrent/later run's `classify_sweep` reads (lock free ⇒ this run died). Mint
    // BEFORE recovery so our own lease is held while we sweep crash-orphans (we never self-classify Dead).
    let host = bridge_core::liveness::host_id();
    let instance_id = format!("{}-{}", std::process::id(), implement::nonce(8));
    let _lease = bridge_core::liveness::acquire_lease(&instance_id)
        .map_err(|e| format!("implement: acquire run lease: {e}"))?;
    let run = bridge_core::run_identity::RunHandle {
        instance_id: instance_id.clone(),
        host: host.clone(),
        lease: _lease.path().to_string_lossy().to_string(),
        start: epoch_secs(),
    };
    operation.lease = Some(_lease);
    let policy: Arc<dyn PolicyEngine> = Arc::new(AutoPolicy);
    let spawn = make_spawn_fn(
        Arc::clone(&policy),
        owner_config_path.clone(),
        run.clone(),
        None,
        120_000,
        worktree_cfg.clone(),
        None,
    );
    let registry = Arc::new(
        bridge_registry::registry::Registry::new_bound_observed(snapshot.clone(), spawn)
            .map_err(|e| format!("implement: registry: {e:?}"))?,
    );
    let executor = bridge_workflow::executor::WorkflowExecutor::new(
        Arc::clone(&registry) as Arc<dyn bridge_core::ports::AgentRegistry>
    );
    preflight_runtimes(
        &snapshot,
        verify_cfg
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|v| v.runtime.as_deref()),
    );

    let telemetry = ImplementAttemptTelemetry::admit(
        &task_id,
        billing,
        accounting_store_path.as_deref(),
        &base,
        &clone,
    )?;
    // F-1 item 1 (review fix): the verify sweep target, keyed on the STABLE source `repo` — the same key
    // `verify::cache_volume_name` hashes over — NEVER the per-run quarantine `clone` (a fresh nonce every
    // run, which would make a SIGKILL-orphaned verify container's owner unrecoverable by the NEXT
    // process's `recover_orphans`; see `verify_sweep_target`'s doc). Computed here (before
    // `owner_config_path` moves below) and `run` is CLONED into `make_spawn_fn` (not moved) so both stay
    // available for `run_warm_loop`.
    let verify_owner = verify_owner_token(&owner_config_path, &repo);
    let verify_target = verify_sweep_target(&verify_cfg, &owner_config_path, &repo);
    let entry_runtimes = run_guard_runtimes(
        &snapshot,
        &owner_config_path,
        verify_target.as_ref().map(|(runtime, _)| runtime.as_str()),
    );
    // Before-first-use crash recovery: reap only DEAD (same host + free lease) orphans of THIS process's
    // owners (`:rw` ∪ `:ro` ∪ verify — F-1 item 1's review fix). This is the SIGKILL-covering path:
    // `RunEndGuard` below is a same-process `Drop` guard and never runs under SIGKILL.
    recover_orphans(
        &snapshot,
        &owner_config_path,
        &host,
        verify_target
            .as_ref()
            .map(|(runtime, owner)| (runtime.as_str(), owner.as_str())),
    );
    if let Some(wc) = &worktree_cfg {
        bridge_worktree::sweep::sweep_orphans_async(
            wc.root.clone(),
            host.clone(),
            &bridge_core::liveness::FsLeaseProbe,
        )
        .await;
    }
    // Label-scoped END-sweep backstop (THIS run's `a2a.run` only, clean-exit/panic path ONLY — see
    // recover_orphans above for the SIGKILL path). Declared BEFORE `warm` → drops AFTER it (the warm
    // `retire` reaps first; this catches anything it missed, including the `:ro` reviewers). The verify
    // runtime is included so the sweep can see verify containers even when [verify].runtime differs from
    // every agent sandbox's runtime (F-1 item 1).
    operation.run_end = Some(RunEndGuard {
        runtimes: run_guard_runtimes(
            &snapshot,
            &owner_config_path,
            verify_target.as_ref().map(|(runtime, _)| runtime.as_str()),
        ),
        instance_id: instance_id.clone(),
    });
    let _wt_run_guard = worktree_cfg.as_ref().and_then(|wc| {
        wc.enabled.then(|| {
            bridge_worktree::sweep::WorktreeRunEndGuard::new(
                wc.root.clone(),
                run.instance_id.clone(),
            )
        })
    });
    let impl_lsp_cache_vol =
        warm_lsp_deps_step(&verify_cfg, profile.as_ref(), &repo, &clone, false);

    // The admitted registry serves review; edit/fix share this lazy warm backend and ACP session.
    if loop_cfg.clone_config.enabled {
        implement_resume::record_container_run(&clone, &run.instance_id)?;
    }
    let warm_impl = build_warm_impl(
        &graph,
        fix_graph.as_deref(),
        &snapshot,
        &owner_config_path,
        &run,
        Arc::clone(&policy),
        &clone_cwd,
        &task_id,
        None,
        impl_lsp_cache_vol.as_deref(),
        profile.as_ref(),
        &repo,
        telemetry.as_ref(),
        "implement_edit",
    )
    .await?;
    let warm_runner = Arc::new(
        resilient::ResilientWarm::new(
            warm_impl.warm.clone(),
            warm_impl.rebuild.clone(),
            warm_impl.session_spec.clone(),
            loop_cfg.max_session_respawns,
            {
                let clone = clone.clone();
                Arc::new(move || implement::reset_worktree_to_head(&clone))
            },
        )
        .with_clone_config_guard(loop_cfg.clone_config.enabled),
    );

    // First edit turn — on the WARM session (off the executor). The edit template now points the agent at
    // `.git/A2A_TASK.md` (no task interpolation), so the prompt itself is small + ASCII regardless of task.
    let edit_vars: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let edit_input = bridge_workflow::template::render(&warm_impl.edit_template, &edit_vars);
    // The edit turn is the attempt's first logical provider turn and gets its
    // own bounded local comparison scope off the shared attempt tally.
    let completed = run_direct_implement_turn(
        warm_runner.as_ref(),
        &warm_impl.impl_session,
        vec![bridge_core::domain::Part { text: edit_input }],
        telemetry.as_ref(),
    )
    .await;

    telemetry.settle_unused_preparation().await;

    // 5. the pure soft-gate decision, then execute its Action. A container exists now, so any post-edit
    // early-return must `retire()` (the RunEndGuard is only the backstop).
    if let Err(e) = warm_runner.acquire_host_custody().await {
        let _ = warm_runner.retire().await;
        return Err(e.into());
    }
    let guard = implement::head_guard(&clone, &branch, &pre);
    let stage = match implement::stage_state(&clone) {
        Ok(s) => s,
        Err(e) => {
            let _ = warm_runner.retire().await;
            finalize_implement_terminal(
                &clone,
                &custody_cfg,
                &no_commit_checkpoint,
                Some(implement_resume::ImplementPhase::Abort),
                &evidence_cfg,
            );
            refusal_finalizer.armed = false;
            return Err(format!("implement: stage check: {e}").into());
        }
    };
    let msg = implement::commit_message(
        spec.section("Commit Message").map(|s| s.content.clone()),
        implement::read_commit_msg_file(&clone),
        spec.title.as_deref().unwrap_or(""),
        &task,
    );
    if msg.1 == implement::CommitSource::Derived {
        eprintln!("[implement] no .git/A2A_COMMIT_MSG — using task-derived message");
    }
    // R5: the settlement epilogue wraps EVERY handled arm. Previously only `Commit` settled, so
    // `Abort` / `NoCommitClean` / `NoCommitDirty` — three of the four terminals, and the common
    // ones — fell through to `Drop` unsettled.
    refusal_finalizer.armed = false;
    settle_worktree_run_end(
        _wt_run_guard.as_ref(),
        match finish_initial_implement_action(
            implement::decide(completed, guard, stage, msg),
            &clone,
            &no_commit_checkpoint,
            &custody_cfg,
            &evidence_cfg,
            warm_runner.as_ref(),
        )
        .await
        {
            Err(error) => Err(error),
            Ok(None) => Ok(()),
            Ok(Some((sha, message))) => {
                let _ = std::fs::remove_file(clone.join(".git").join("A2A_COMMIT_MSG")); // R13 hygiene
                                                                                         // ADR-0026: build the resume checkpoint (FirstCommitCreated) before the loop.
                let mut prod_ckpt = implement_resume::ProdCheckpoint {
                    clone: clone.clone(),
                    ck: implement_resume::ImplementCheckpoint {
                        current_commit: Some(sha.clone()),
                        original_message: Some(message.clone()),
                        phase: implement_resume::ImplementPhase::FirstCommitCreated,
                        ..no_commit_checkpoint
                    },
                };
                let _ = implement_resume::save_checkpoint(&clone, &prod_ckpt.ck);
                let subject = message.lines().next().unwrap_or("").to_string();
                let WarmImpl {
                    impl_session,
                    fix_template,
                    ..
                } = warm_impl;
                let outcome_phase = run_warm_loop(
                    &clone,
                    &repo,
                    &branch,
                    &task,
                    &base_sha,
                    &task_id,
                    sha,
                    &message,
                    &subject,
                    1, // start_attempt (fresh run)
                    loop_cfg.max_attempts,
                    fix_graph.is_some(),
                    warm_runner.as_ref(),
                    &impl_session,
                    &clone_cwd,
                    &verify_cfg,
                    profile.as_ref(),
                    &review_cfg,
                    &wf_map,
                    &executor,
                    fix_template,
                    &mut prod_ckpt,
                    &custody_cfg,
                    depth,
                    telemetry,
                    &run,
                    &verify_owner,
                    &evidence_cfg,
                )
                .await;
                if merge_requested {
                    // merge_after_loop exits on terminal outcomes: settle before transferring the
                    // guard, while both settlement and landing still have uninterrupted custody.
                    settle_worktree_run_end(_wt_run_guard.as_ref(), ());
                    merge_after_loop(
                        true,
                        outcome_phase,
                        merge_cfg,
                        &custody_cfg,
                        &evidence_cfg,
                        &clone,
                        &root,
                        onto.as_deref(),
                        &mut operation,
                        &entry_runtimes,
                    )
                    .await
                } else {
                    // The lifecycle owner keeps custody through the settlement epilogue and
                    // its container backstop on return.
                    Ok(())
                }
            }
        },
    )
}

/// Execute the initial post-edit decision under writer custody. Terminal paths always publish their
/// checkpoint/evidence and settle the writer, even when committing or publishing fails. A successful
/// commit leaves the warm session available for verify/review/fix.
pub(crate) async fn finish_initial_implement_action(
    action: implement::Action,
    clone: &Path,
    checkpoint: &implement_resume::ImplementCheckpoint,
    custody: &bridge_controller::custody_push::CustodyConfig,
    evidence: &bridge_controller::evidence::EvidenceConfig,
    runner: &resilient::ResilientWarm,
) -> Result<Option<(String, String)>, BoxError> {
    use implement_resume::ImplementPhase;
    let (phase, result) = match action {
        implement::Action::Commit(message) => match implement::host_commit(clone, &message) {
            Ok(sha) => return Ok(Some((sha, message))),
            Err(error) => {
                eprintln!(
                    "[implement] commit failed; clone left at {}",
                    clone.display()
                );
                (ImplementPhase::CommitFailed, Err(error.into()))
            }
        },
        implement::Action::Abort(reason) => {
            eprintln!(
                "[implement] {reason} — NO commit; clone left at {}",
                clone.display()
            );
            (
                ImplementPhase::Abort,
                Err(format!("implement: {reason}").into()),
            )
        }
        implement::Action::NoCommitClean => {
            println!(
                "implement: made no changes; clone left at {}",
                clone.display()
            );
            (ImplementPhase::NoCommitClean, Ok(None))
        }
        implement::Action::NoCommitDirty => {
            eprintln!("[implement] agent edited but staged NOTHING — NOT committing (agent owns staging). Clone left at {} for inspection.", clone.display());
            (ImplementPhase::NoCommitDirty, Ok(None))
        }
    };
    finalize_implement_terminal(clone, custody, checkpoint, Some(phase), evidence);
    report_agent_reply(clone);
    let _ = runner.retire().await;
    result
}

pub(crate) fn finalize_implement_terminal(
    clone: &Path,
    cfg: &bridge_controller::custody_push::CustodyConfig,
    ck: &implement_resume::ImplementCheckpoint,
    phase: Option<implement_resume::ImplementPhase>,
    evidence_cfg: &bridge_controller::evidence::EvidenceConfig,
) {
    let mut ck = ck.clone();
    if let Some(phase) = phase {
        ck.phase = phase;
        ck.updated_at_ms = implement_resume::now_ms();
        bridge_controller::custody_push::finalize_terminal(clone, cfg, &ck, evidence_cfg);
    } else {
        bridge_controller::custody_push::finalize_refused_resume(clone, cfg, &ck, evidence_cfg);
    }
}

pub(crate) struct RefusedResumeFinalizer {
    clone: PathBuf,
    ck: implement_resume::ImplementCheckpoint,
    cfg: bridge_controller::custody_push::CustodyConfig,
    armed: bool,
    clone_ready: bool,
    abort: bool,
    evidence: bridge_controller::evidence::EvidenceConfig,
}
impl Drop for RefusedResumeFinalizer {
    fn drop(&mut self) {
        if self.armed {
            if self.abort {
                self.ck.phase = implement_resume::ImplementPhase::Abort;
                self.ck.updated_at_ms = implement_resume::now_ms();
                let _ = implement_resume::save_checkpoint(&self.clone, &self.ck);
            }
            if self.clone_ready {
                finalize_implement_terminal(&self.clone, &self.cfg, &self.ck, None, &self.evidence);
            } else {
                bridge_controller::custody_push::finalize_terminal_without_git(
                    &self.clone,
                    &self.cfg,
                    &self.ck,
                    &self.evidence,
                );
            }
        }
    }
}

pub(crate) async fn implement_resume_cmd(
    resume_id: &str,
    config_path: &Path,
    merge_requested: bool,
    onto: Option<&str>,
    depth_override: Option<review::Depth>,
) -> Result<(), BoxError> {
    let raw = std::fs::read_to_string(config_path)
        .map_err(|e| format!("implement --resume: read config {config_path:?}: {e}"))?;
    let cfg = config::RegistryConfig::parse(&raw)
        .map_err(|e| format!("implement --resume: config parse: {e}"))?;
    let worktree_cfg =
        resolve_worktree_runtime_cfg(&cfg).map_err(|e| format!("implement --resume: {e}"))?;
    let loop_cfg = cfg
        .implement
        .as_ref()
        .map(|t| t.to_config())
        .transpose()
        .map_err(|e| format!("implement --resume: [implement] config: {e}"))?
        .unwrap_or_default();
    let root = cfg
        .allowed_cwd_root
        .clone()
        .ok_or("implement --resume: config needs allowed_cwd_root")?;
    let root = std::fs::canonicalize(&root)
        .map_err(|e| format!("implement --resume: allowed_cwd_root {root:?}: {e}"))?;
    let clone = implement_resume::resolve_clone(&root, resume_id)?;
    let mut _operation = ImplementRunCustody::acquire(&clone)
        .map_err(|e| format!("implement --resume: run {resume_id} is busy: {e}"))?;
    let ck = implement_resume::load_checkpoint(&clone)?;
    let _clone_policy = bridge_controller::clone_config::ClonePolicyScope::install(
        &clone,
        loop_cfg.clone_config.clone(),
    )
    .inspect_err(|_| {
        bridge_controller::custody_push::finalize_terminal_without_git(
            &clone,
            &cfg.custody,
            &ck,
            &cfg.evidence,
        );
    })?;
    let mut refusal_finalizer = RefusedResumeFinalizer {
        clone: clone.clone(),
        ck: ck.clone(),
        cfg: cfg.custody.clone(),
        armed: true,
        clone_ready: false,
        abort: false,
        evidence: cfg.evidence.clone(),
    };
    let clone_cwd = bridge_core::SessionCwd::parse(&clone.to_string_lossy())?;
    // Admit the registry before recovery effects, retaining parsed cfg for later workflow admission.
    let mut snapshot = config::RegistryConfig::parse(&raw)?.into_snapshot()?;
    for entry in &mut snapshot.entries {
        entry.session_cwd = Some(clone_cwd.as_str().to_string());
    }
    let owner_config_path =
        std::fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    let host = bridge_core::liveness::host_id();
    let instance_id = format!("{}-{}", std::process::id(), implement::nonce(8));
    let _lease = bridge_core::liveness::acquire_lease(&instance_id)
        .map_err(|e| format!("implement --resume: acquire run lease: {e}"))?;
    let run = bridge_core::run_identity::RunHandle {
        instance_id: instance_id.clone(),
        host: host.clone(),
        lease: _lease.path().to_string_lossy().to_string(),
        start: epoch_secs(),
    };
    _operation.lease = Some(_lease);
    let policy: Arc<dyn PolicyEngine> = Arc::new(AutoPolicy);
    let spawn = make_spawn_fn(
        Arc::clone(&policy),
        owner_config_path.clone(),
        run.clone(),
        None,
        120_000,
        worktree_cfg.clone(),
        None,
    );
    let registry = Arc::new(
        bridge_registry::registry::Registry::new_bound_observed(snapshot.clone(), spawn)
            .map_err(|e| format!("implement --resume: registry: {e:?}"))?,
    );
    let executor = bridge_workflow::executor::WorkflowExecutor::new(
        Arc::clone(&registry) as Arc<dyn bridge_core::ports::AgentRegistry>
    );
    // Registry admission precedes recovery; runtime-confirmed custody precedes clone Git.
    let entry_runtimes =
        prepare_clone_entry(&raw, config_path, &clone, &ck.source_repo, true).await?;
    refusal_finalizer.clone_ready = true;
    implement_resume::validate_resumable(&ck)?;
    let resume_sha = implement_resume::reconcile_head(&clone, &ck)?;
    refusal_finalizer.abort = true;

    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let wf_map = cfg
        .load_workflows(&base)
        .map_err(|e| format!("implement --resume: workflow load: {e}"))?;
    let wf_id = bridge_core::ids::WorkflowId::parse(ck.edit_workflow.clone()).map_err(|e| {
        format!(
            "implement --resume: workflow id {:?}: {e:?}",
            ck.edit_workflow
        )
    })?;
    let graph = wf_map.get(&wf_id).cloned().ok_or_else(|| {
        format!(
            "implement --resume: unknown workflow {:?}",
            ck.edit_workflow
        )
    })?;
    let fix_wf_id = bridge_core::ids::WorkflowId::parse(ck.fix_workflow.clone()).map_err(|e| {
        format!(
            "implement --resume: fix workflow id {:?}: {e:?}",
            ck.fix_workflow
        )
    })?;
    let fix_graph = wf_map.get(&fix_wf_id).cloned();
    let verify_cfg = cfg.verify.as_ref().map(|t| t.to_config());
    let resume_lang = resume_lang_arg(&ck.resolved_lang);
    let profile = select_profile(&cfg, &resume_lang, &ck.source_repo)
        .map_err(|e| format!("implement: language profile (resume): {e}"))?;
    let review_cfg = cfg.review.as_ref().map(|t| t.to_config());
    let evidence_cfg = cfg.evidence.clone();
    let custody_cfg = cfg.custody.clone();
    custody_cfg.validate()?;
    let merge_cfg = cfg.merge.as_ref().map(|m| m.to_config()); // ADR-0027: parsed pre-move (--merge sugar)
    let billing = cfg.billing_provider_v1()?;
    let accounting_store_path = cfg.store.as_ref().map(|store| store.path.clone());
    // Same verify-runtime gate as the implement path (reject a disallowed runtime into ConfigError).
    let verify_cfg = config::gate_verify_runtime(verify_cfg, &snapshot.allowed_cmds);

    preflight_runtimes(
        &snapshot,
        verify_cfg
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|v| v.runtime.as_deref()),
    );

    let subject = implement::commit_subject(&clone).unwrap_or_else(|_| {
        ck.original_message
            .as_deref()
            .and_then(|m| m.lines().next())
            .unwrap_or("")
            .to_string()
    });
    let original_message = ck
        .original_message
        .clone()
        .unwrap_or_else(|| subject.clone());
    let telemetry = ImplementAttemptTelemetry::admit(
        &ck.task_id,
        billing,
        accounting_store_path.as_deref(),
        &base,
        &clone,
    )?;
    // F-1 item 1 (review fix): same STABLE-repo-keyed derivation as implement_cmd — `ck.source_repo` is
    // the persisted SOURCE repo path (survives across resumes), never the resume clone. See
    // `verify_owner_token`'s doc for why the owner must be repo-keyed, not clone-keyed.
    let verify_owner = verify_owner_token(&owner_config_path, &ck.source_repo);
    let verify_target = verify_sweep_target(&verify_cfg, &owner_config_path, &ck.source_repo);
    // Before-first-use crash recovery — the SIGKILL-covering path (`RunEndGuard` below never runs under
    // SIGKILL; it's a same-process `Drop` guard).
    recover_orphans(
        &snapshot,
        &owner_config_path,
        &host,
        verify_target
            .as_ref()
            .map(|(runtime, owner)| (runtime.as_str(), owner.as_str())),
    );
    if let Some(wc) = &worktree_cfg {
        bridge_worktree::sweep::sweep_orphans_async(
            wc.root.clone(),
            host.clone(),
            &bridge_core::liveness::FsLeaseProbe,
        )
        .await;
    }
    _operation.run_end = Some(RunEndGuard {
        runtimes: run_guard_runtimes(
            &snapshot,
            &owner_config_path,
            verify_target.as_ref().map(|(runtime, _)| runtime.as_str()),
        ),
        instance_id: instance_id.clone(),
    });
    let _wt_run_guard = worktree_cfg.as_ref().and_then(|wc| {
        wc.enabled.then(|| {
            bridge_worktree::sweep::WorktreeRunEndGuard::new(
                wc.root.clone(),
                run.instance_id.clone(),
            )
        })
    });

    let impl_lsp_cache_vol = warm_lsp_deps_step(
        &verify_cfg,
        profile.as_ref(),
        &ck.source_repo,
        &clone,
        false,
    );
    let suffix = format!("r{}", implement::nonce(6));
    if loop_cfg.clone_config.enabled {
        implement_resume::record_container_run(&clone, &run.instance_id)?;
    }
    // The loop owns future writer custody; entry failures preserve metadata without clone Git.
    refusal_finalizer.clone_ready = false;
    let warm_impl = build_warm_impl(
        &graph,
        fix_graph.as_deref(),
        &snapshot,
        &owner_config_path,
        &run,
        Arc::clone(&policy),
        &clone_cwd,
        &ck.task_id,
        Some(&suffix),
        impl_lsp_cache_vol.as_deref(),
        profile.as_ref(),
        &ck.source_repo,
        telemetry.as_ref(),
        "implement_fix",
    )
    .await?;
    let warm_runner = Arc::new(
        resilient::ResilientWarm::new(
            warm_impl.warm.clone(),
            warm_impl.rebuild.clone(),
            warm_impl.session_spec.clone(),
            loop_cfg.max_session_respawns,
            {
                let clone = clone.clone();
                Arc::new(move || implement::reset_worktree_to_head(&clone))
            },
        )
        .with_clone_config_guard(loop_cfg.clone_config.enabled),
    );

    let mut prod_ckpt = implement_resume::ProdCheckpoint {
        clone: clone.clone(),
        ck: ck.clone(),
    };
    let task = format!(
        "{}\n\nPrior session state is unavailable; the repository tree and committed diff are authoritative.",
        ck.task_brief
    );
    let WarmImpl {
        impl_session,
        fix_template,
        ..
    } = warm_impl;
    // Resume precedence (replay-correct): None -> checkpoint; Some(d) -> override and persist
    // (Some(Auto) clears a forced checkpoint). forced_depth=None re-sizes each attempt.
    let depth = resolve_resume_depth(depth_override, ck.forced_depth.as_deref());
    if depth_override.is_some() {
        prod_ckpt.ck.forced_depth = depth.to_forced_str();
        let _ = implement_resume::save_checkpoint(&clone, &prod_ckpt.ck);
    }
    refusal_finalizer.armed = false;
    let outcome_phase = run_warm_loop(
        &clone,
        &ck.source_repo,
        &ck.branch,
        &task,
        &ck.base_commit,
        &ck.task_id,
        resume_sha,
        &original_message,
        &subject,
        ck.attempt_next,
        ck.loop_max_attempts,
        fix_graph.is_some(),
        warm_runner.as_ref(),
        &impl_session,
        &clone_cwd,
        &verify_cfg,
        profile.as_ref(),
        &review_cfg,
        &wf_map,
        &executor,
        fix_template,
        &mut prod_ckpt,
        &custody_cfg,
        depth,
        telemetry,
        &run,
        &verify_owner,
        &evidence_cfg,
    )
    .await;
    settle_worktree_run_end(
        _wt_run_guard.as_ref(),
        merge_after_loop(
            merge_requested,
            outcome_phase,
            merge_cfg,
            &custody_cfg,
            &evidence_cfg,
            &clone,
            &root,
            onto,
            &mut _operation,
            &entry_runtimes,
        )
        .await,
    )
}

/// Dispatcher-level `--help`/`-h` for `merge` is handled in `main.rs` (this constant is
/// `pub` so the top-level dispatcher can print it) BEFORE `merge_cmd`'s own parser runs —
/// its merge-flag-only loop would otherwise reject `--help` as an
/// "unexpected arg".
pub const MERGE_USAGE: &str = "\
usage: a2a-bridge merge <id> [--config <path>] [--onto <branch>] [--integrate-current] [--force]

Land an Approved `implement` run's commit into its source_repo, re-authored to the operator,
via `git commit-tree` + `git push --force-with-lease`.
  <id>             the run id (the clone dir name under .a2a-implement/)
  --config <path>  registry config providing allowed_cwd_root + [merge] (default: ./a2a-bridge.toml)
  --onto <branch>  target branch to land onto (else [merge].target_ref, else the run's base_ref)
  --integrate-current
                    three-way integrate the run delta onto the current target before its lease push;
                    use only for an inspected parallel sibling (default requires target == run base)
  --force          also allow landing a LoopStopped (not Approved) run";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MergeCliArgs {
    pub(crate) id: String,
    pub(crate) config_path: PathBuf,
    pub(crate) onto: Option<String>,
    pub(crate) force: bool,
    pub(crate) mode: merge::MergeMode,
}

pub(crate) fn parse_merge_args(args: &[String]) -> Result<MergeCliArgs, BoxError> {
    let mut id: Option<String> = None;
    let mut config_path = std::path::PathBuf::from(CONFIG_PATH);
    let mut onto: Option<String> = None;
    let mut force = false;
    let mut mode = merge::MergeMode::ExactBase;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config_path = args.get(i).ok_or("merge: --config needs a path")?.into();
            }
            "--onto" => {
                i += 1;
                onto = Some(args.get(i).ok_or("merge: --onto needs a branch")?.clone());
            }
            "--force" => force = true,
            "--integrate-current" => mode = merge::MergeMode::IntegrateCurrent,
            s if !s.starts_with('-') && id.is_none() => id = Some(s.to_string()),
            s => return Err(format!("merge: unexpected arg {s:?}").into()),
        }
        i += 1;
    }
    let id = id.ok_or(
        "merge: missing <id> (usage: a2a-bridge merge <id> [--onto <branch>] [--integrate-current] [--force])",
    )?;
    Ok(MergeCliArgs {
        id,
        config_path,
        onto,
        force,
        mode,
    })
}

/// `a2a-bridge merge <id> [--config <path>] [--onto <branch>] [--integrate-current] [--force]`
pub async fn merge_cmd(args: &[String]) -> Result<(), BoxError> {
    let parsed = parse_merge_args(args)?;
    let config_path = std::fs::canonicalize(&parsed.config_path)
        .map_err(|e| format!("merge: config {}: {e}", parsed.config_path.display()))?;
    let raw =
        std::fs::read_to_string(&config_path).map_err(|e| format!("merge: read config: {e}"))?;
    let cfg =
        config::RegistryConfig::parse(&raw).map_err(|e| format!("merge: config parse: {e}"))?;
    let root = cfg
        .allowed_cwd_root
        .clone()
        .ok_or("merge: config needs allowed_cwd_root")?;
    let root = std::fs::canonicalize(&root)
        .map_err(|e| format!("merge: allowed_cwd_root {root:?}: {e}"))?;
    let mcfg = cfg
        .merge
        .as_ref()
        .map(|m| m.to_config())
        .transpose()
        .map_err(|e| format!("merge: {e}"))?;
    let clone =
        implement_resume::resolve_clone(&root, &parsed.id).map_err(|e| format!("merge: {e}"))?;

    let operation = implement_resume::acquire_operation_lock(&clone)?;
    let loop_cfg = cfg
        .implement
        .as_ref()
        .map(|t| t.to_config())
        .transpose()?
        .unwrap_or_default();
    let _clone_policy =
        bridge_controller::clone_config::ClonePolicyScope::install(&clone, loop_cfg.clone_config)?;
    let checkpoint = implement_resume::load_checkpoint(&clone)?;
    prepare_clone_entry(&raw, &config_path, &clone, &checkpoint.source_repo, false).await?;

    push_custody_checkpoint(&clone, &cfg.custody, None);
    let mut post = |clone: &Path, ck: &implement_resume::ImplementCheckpoint| {
        post_landing_custody(clone, ck, &cfg.custody, &cfg.evidence)
    };
    let mut hooks = merge::MergeHooks {
        custody: &cfg.custody,
        evidence: &cfg.evidence,
        post_landing: &mut post,
    };
    let outcome = merge::merge_clone_with_operation_lock(
        operation,
        mcfg.as_ref(),
        &clone,
        &root,
        parsed.onto.as_deref(),
        parsed.force,
        parsed.mode,
        Some(&mut hooks),
    );
    use std::io::Write;
    std::io::stdout().flush().ok();
    std::process::exit(outcome.code());
}
